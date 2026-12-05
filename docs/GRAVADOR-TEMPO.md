# O tempo do gravador (cast-mux `Writer`, o mux, a taxa de quadros)

O modelo que toda correção de gravação e recuperação segue. Um caso que o contrarie é um defeito do código ou deste
texto, nunca uma exceção. O teste `crates/cast-mux/tests/writer_recovery.rs` simula as classes abaixo (relógio
simulado) e confere cada invariante.

## Tempos

- **Tempo de mídia**: o relógio da gravação com as pausas descontadas (`Pauses::media_ns`). Um quadro recebe o seu na
  captura (`received_ns`); o som conta amostras. As amostras levam só esse tempo, nunca o relógio de parede do mux.
- **"Agora" do gravador**: até onde o tempo de mídia já foi, sabido por dois caminhos:
  - o **tique** (`Writer::tick`): o mux o dá só quando a fila esvaziou de verdade (`recv_timeout` esgotou: nada veio
    em 250 ms, nada espera). O "agora" é o tempo de mídia da captura naquele instante (`media_now`; nenhum durante a
    pausa). Nunca antes de uma mensagem que espera na fila;
  - o **som**: cada pacote leva o "agora" até onde o som foi desde que o quadro na tela chegou (o avanço dele, então o
    atraso do som não importa).
- O "agora" pode passar do próximo quadro (um quadro ainda no codificador, o mux atrás do disco). Por isso nada do que
  ele decide é definitivo (abaixo).

## Invariantes do arquivo

1. **Cada quadro no seu tempo**: o primeiro em 0 (a tela está lá desde o começo), cada um dos outros no seu pts, cada
   um dura até o seguinte. Nenhuma duração 0, nenhum buraco que a fonte não teve, nenhum quadro empurrado para depois
   de um palpite.
2. **Som contínuo e no seu tempo**: cada pacote fica no seu tempo (a contagem de amostras da captura, que já corrige
   deriva e falhas dela) e começa onde o anterior acabou: os pacotes que não chegaram ao gravador (a fila cheia, um disco
   travado) viram silêncio no lugar deles, e um pacote cujo tempo já está coberto fica de fora; assim o som nunca passa
   à frente da imagem. Com vídeo, **toda trilha de som começa em 0**, como a imagem: o som que começa depois (o do
   computador 9 s depois; o primeiro pacote de qualquer um, alguns ms depois) vem precedido de silêncio desde 0. Os
   pacotes do Opus duram 2,5, 5, 10 ou 20 ms, então o som todo vai para o múltiplo de 2,5 ms mais perto do seu
   primeiro pacote: **no máximo 1,25 ms** do seu tempo, o mesmo para a trilha inteira. Assim a duração é onde a última
   trilha termina, e todos os players leem a mesma: o ffmpeg soma o começo de uma trilha que começa depois ao fim dela
   (que já conta esse começo), mas só quando vê esse começo (numa tela parada não vê): uma trilha começando 19 ms
   depois era lida 22,358 s ou 22,339 s conforme o caso (rodada 33). O silêncio é um pacote CELT de 1 byte (o TOC)
   por pacote de 2,5, 5, 10 ou 20 ms. Gravações de antes disso, com o som começando até 20 ms depois, continuam sendo
   recuperadas; nelas um player que veja esse começo lê até 20 ms a mais do que a página diz.
3. **O que foi escrito não muda**, com estas exceções, todas escritas no lugar:
   - enquanto grava, **4 bytes**: a duração do último quadro no disco quando nada veio depois dele (a tela parada),
     e os 4 bytes do tipo da caixa do índice de cada fragmento (`free` → `moof`, item 5);
   - no fim (`finish`), a duração do filme no cabeçalho (`mvhd` e `mehd`, 8 bytes cada, que ficam 0 até lá) e, depois
     do último fragmento, o índice de busca (`mfra`); a recuperação escreve o mesmo, publica os fragmentos finais ainda
     `free` e tira a cauda rasgada (guardada inteira antes).

   A duração do último quadro é **provisória**: o "agora" a estica; o próximo quadro a reescreve no lugar para terminar
   exatamente no pts dele (encolhe se o "agora" passou dele, cresce se ele veio depois), antes de qualquer fragmento
   seguinte (o sync dele, antes de ele ser publicado, a leva junto). Os 4 bytes vão num só `pwrite`: uma queda do programa não os rasga.
   Numa queda de energia bem no meio dessa escrita, com os 4 bytes cruzando um setor, a duração lida misturaria a velha
   e a nova; o pior caso é ela passar do fragmento seguinte, que então não confere o tempo: a recuperação termina o
   arquivo antes dele e guarda o resto inteiro na `.cauda` (nada é apagado).
4. **Cortes de fragmento**: no keyframe, quando o que espera passa de ½ fragmento (os keyframes vêm a cada 2 s de
   mídia: em geral cada fragmento tem 2 s; depois de um corte fora deles, o keyframe seguinte realinha). Fora disso,
   só quando:
   - o quadro na tela está lá há ½ fragmento: vai para o disco (esticável, item 3);
   - o vídeo espera há 1¼ fragmento sem keyframe (fonte lenta, codificador que não deu keyframe, um corte fora do
     keyframe antes);
   - o som espera 1 fragmento com a imagem já no disco ou sem vídeo, ou 1¼ com quadros esperando (assim ele nunca corta
     antes do keyframe numa tela que se move);
   - 48 MB pendentes, ou 60 000 amostras.
5. **Publicação**: o índice de cada fragmento vai como `free`, depois os dados; um fio próprio do gravador (o
   publicador), na ordem, faz o `fdatasync` dos dados e então troca o índice para `moof` (que vai para o disco com o
   sync seguinte, ou com o do fim). O mux nunca espera um sync, nem gravando nem quando falha: só espera quando 3
   fragmentos aguardam publicação. Numa falha ele avisa primeiro e depois larga o gravador; o publicador largado termina
   sozinho o que recebeu (ninguém o espera; ele segura a trava de gravação do arquivo até lá). **Conta só quem está
   parado num sync**: um publicador em que ninguém mais grava (largado, ou de uma gravação já parada cujo arquivo está
   terminando, item 6) conta, no disco dele (o `st_dev` do arquivo), enquanto está dentro de um `fdatasync` (também o
   sync final do `finish`), e deixa de contar quando o sync volta ou quando ele acaba. A conta é feita na hora em que é
   pedida, do estado de cada um (nada a manter: largar e acabar ao mesmo tempo nunca deixa um a mais, e uma gravação
   parada já presa num sync conta na hora). Com 16 parados num disco que não termina nada, nenhum arquivo novo é
   começado **nesse disco** (os fios não se acumulam); gravações em outro disco começam e terminam (o serviço não fica
   preso no fim de nenhuma: item 6; rodada 33: um disco travado impedia gravar em qualquer outro até reiniciar; contava
   todo publicador largado até acabar, também os de gravações que acabaram em "nenhum quadro chegou"). Só o fim da
   gravação espera o disco, num fio próprio (item 6): `finish` espera o publicador e o sync final, para o arquivo ficar
   terminado. A recuperação
   aceita até 4 fragmentos finais ainda `free`, conferindo os dados de cada um. Um fragmento só conta
   (`video_fragments`, o que põe uma substituição no lugar da gravação antiga) depois de publicado.
6. **Nenhuma chamada do serviço espera o disco** (rodada 34: com os syncs presos, `record.stop` não respondia e toda
   gravação, em qualquer disco, era recusada com "a última gravação ainda está sendo parada"). O fim de uma gravação
   tem duas partes:
   - **parar** (o `record.stop`, sem o disco): a captura para (os fios dela e o compositor, nunca o disco) e o
     arquivo vai para um fio que o termina; o lugar do serviço fica livre **na hora**, e uma gravação nova começa:
     noutro disco sempre, no mesmo enquanto ele não passa do limite do item 5;
   - **terminar no disco** (nesse fio, quanto o disco levar): o que ainda estava na fila do mux, o publicador, o sync
     final, a duração e o índice, os ISO, o lugar de uma substituição. A gravação parada conta no limite do seu disco
     enquanto espera um sync, como um publicador largado.
   A resposta do `record.stop` diz o que o arquivo tem se ele termina em até 5 s; senão diz que está terminando no
   disco (`finishing: true`, com o caminho), e o evento `recording_stopped` (com a duração) ou `recording_failed` diz
   quando acabou de verdade. Enquanto isso o `record.status` lista o que está terminando (`finishing`, com o caminho
   e, de uma gravação que falhou, o motivo), a trava de gravação do arquivo continua com o serviço (a recuperação e
   uma gravação nova no mesmo nome não mexem nele). Uma gravação que falhou termina do mesmo jeito, sem segurar o
   lugar. O fim do serviço espera o que está terminando até 30 s; o que não terminou fica para a recuperação.
   **Com a trava do serviço só se decide qual gravação, pela memória** (rodada 35: um clipe pedido com o disco preso
   esperava o mux 5 s com a trava; rodada 36: o clipe ainda olhava no disco se o nome estava livre, com a trava, e
   com os metadados do disco parados status, marcador e stop esperavam 6 s atrás dele). A trava guarda só o estado
   do lugar (livre, começando, gravando, parando), com cada gravação em duas partes: o **dono** (que para, cancela,
   solta a captura: tirado da trava antes de usado) e a **parte viva** (status, marcador, pausa, cópia do replay:
   compartilhada, e chamada depois de soltar a trava). Nada alcançável com a trava segura chama a gravação nem toca
   no sistema de arquivos (abrir, olhar metadados, criar, renomear, sincronizar, fechar); a única coisa que muda nela
   além do lugar é uma bandeira na memória (a gravação publicada). Nem espera outra trava que alguém segure durante
   uma escrita: se quem chama é a janela pergunta-se antes de tomar a trava, e um evento é escrito para a janela
   registrada sem a trava dela (com uma janela que não lê, só a conexão dela espera; antes, todas as chamadas
   esperavam até o limite da escrita). Os testes vigiam isso: um filtro seccomp nos fios
   do teste vê cada chamada de arquivos, e uma feita com a trava segura reprova (`lockwatch`); com todas elas paradas,
   cada chamada cumpre o seu limite. E a parte viva da gravação de verdade também é só memória: o status lê CPU,
   memória e GPU de uma cópia que um fio próprio atualiza a cada segundo; o resto vem depois, fora dela:
   - o **buffer de replay** vive na memória, dividido entre o mux (que o enche) e o gravador (que o copia): a cópia
     nunca passa pelo mux, que um disco preso pode segurar (a fila do publicador cheia); "vazio" só quando está;
   - o **clipe** ganha o nome pela memória (o da gravação e o momento) e é criado, exclusivo, no fio que o escreve:
     com o nome ocupado (dois clipes no mesmo segundo), vai para "(2)", "(3)"…, nunca por cima de nada; cada nome é
     reservado na memória do serviço antes de tentado no disco (mesmo o de um clipe que nem chegou a criar o arquivo),
     então nunca dois clipes em andamento vão pelo mesmo nome; os nomes de um clipe voltam a ficar livres quando ele
     acaba (o arquivo dele, se ficou, segura o seu no disco), e o id é o que nomeia cada um no que se diz dele. Os ids
     praticamente nunca se repetem entre um serviço e o seguinte (rodada 38: cada serviço contava do 0, e a janela tomava
     o clipe novo pelo de um serviço anterior): começam por um número de cada serviço, aleatório, de 33 bits, acima dos
     primeiros 20 (onde os ids de uma vida do serviço são contados: um milhão), então dois serviços começam no mesmo
     número uma vez em uns 8,6 bilhões (rodada 39: eram 21 bits, uma vez em 2 milhões, e se dizia "nunca"); abaixo de
     2^53, exato em qualquer JSON; e o `capabilities` diz onde começam (`ids_from`), o que deixa comparar duas
     vidas do serviço de fora (rodada 39: o único teste rodava dois serviços num processo só, onde o contador do processo
     bastava para separá-los); a janela também esquece o que um serviço disse dos clipes quando ele vai
     embora; e a resposta de erro do `record.replay` traz o id do clipe (`data.id`), o mesmo do `replay_failed`. **Um clipe é nomeado por um id**
     que o serviço dá na resposta do `record.replay` e repete em tudo o que diz dele: em `finishing` (com `clip: true`),
     em `replay_saved`/`replay_failed` e na lista `clips` do status; o caminho é só onde ele está, ou vai estar, naquele
     momento (rodada 37: renomeado no caminho, "(2)", ele era seguido pelo nome da resposta e a janela nunca mais o
     achava). É listado em `finishing` como o arquivo de uma gravação: a resposta espera no máximo 5 s, e senão diz que
     está terminando (`finishing: true`); `replay_saved` (com a duração) ou `replay_failed` diz quando acabou e onde
     ficou, e o `record.status` guarda como acabaram os últimos clipes (`clips`: o id, o caminho, `saved`, a duração ou
     o motivo); ele conta no limite do seu disco enquanto espera o sync final (item 5). **Quem diz se o clipe foi salvo
     é o serviço, nunca o arquivo** (rodada 36: com o `fsync` falhando, o serviço dizia "não salvo" e a janela dizia
     "Salvo" porque o arquivo parecia inteiro): a janela segue o clipe pelo id, ouve `replay_saved`/`replay_failed` e,
     se o evento não chega nela (outra janela é a do serviço), lê o `clips` do status, e diz o fim onde ele ficou; "não
     se sabe" só quando o serviço não diz nada dele: saiu antes, ou o que responde agora é outro serviço, que não o
     conhece (os ids praticamente nunca se repetem entre serviços, e a janela esquece o que um serviço disse quando ele vai
     embora). O botão e o F9 são o mesmo pedido, e dizem o mesmo no cartão e no aviso
     do alto da janela. Um clipe que falha não deixa nada que pareça salvo: sem nada gravado (vazio, ou só o
     cabeçalho, ou um pedaço de fragmento que nada lê), o arquivo some (o nosso, pela identidade) e o motivo diz isso; com
     algo que toca, vai para o lado com um nome que diz que está incompleto ("· incompleta"), nunca fica no nome do
     clipe, e o motivo diz onde;
   - o **marcador** é tomado na parte viva (o momento, na lista em memória) e salvo por um fio próprio dos
     marcadores: a resposta espera no máximo 1 s pelo disco, e diz se não deu para escrever; a lista vai para o disco
     quando ele termina, e com o arquivo, no fim. Cada mudança da lista é uma geração nova; o fio, acordado, escreve
     sempre a lista **como está agora** (nunca uma cópia entregue a ele) e diz a geração que escreveu; um marcador
     espera a sua (ou uma mais nova), e o fim manda escrever a lista como está e espera essa geração (a mais nova,
     pela construção, mesmo a de um marcador cujo salvamento não chegou a rodar). Assim dois marcadores ao mesmo tempo nunca
     perdem um (rodada 36: cada um entregava a sua cópia, elas podiam chegar fora de ordem, e a mais velha, escrita
     por último, apagava o marcador mais novo, também no fim). Uma escrita que falha não deixa temporário vazio nem
     pela metade; um com a lista inteira cujo sync ou rename falhou fica, para a recuperação adotar se o processo
     terminar antes de uma escrita melhor.

## Perda numa queda

Por trilha, o que estava pendente mais a fila do mux. Pelos cortes do item 4, cada trilha (o vídeo, cada som) perde
**no máximo 1¼ fragmento e um tique: uns 3 s**. Um disco lento não soma a isso numa queda do programa: o mux não espera
o `fdatasync` (item 5), e o que foi escrito está no cache do sistema. Um disco mais lento que os dados (um `fdatasync`
de mais de 2 s, sempre) acaba segurando o mux (3 fragmentos à espera), a fila do mux (512 mensagens) segura uns 4 s, e
só então a captura deixa quadros de fora. Numa queda de energia, vale para o que o `fdatasync` já confirmou: no
máximo os 3 fragmentos que aguardavam publicação somam à perda.

## A taxa de quadros (`cast_core::rate::Rate`)

Uma fonte pode mandar mais quadros que a taxa da gravação (60 q/s para 30), ou mandar por dano (o niri só manda quando
a tela muda). A taxa escolhe:

- o **lugar** de cada quadro é um intervalo I = 1/taxa depois do lugar do anterior que entrou (ou depois dele mesmo, se
  veio mais tarde: uma fonte que parou e volta recomeça onde está); um quadro entra se chega até 0,6 I antes do seu
  lugar (o algoritmo GCRA: na média nunca mais que a taxa, e no máximo um quadro a mais numa rajada). Uma fonte na taxa
  ou abaixo dela, cada quadro fora do seu tempo até 30% de I para qualquer lado, não perde nenhum;
- um quadro **mais adiantado que isso não é jogado fora**: fica **retido** (o buffer não volta ao compositor) e é
  entregue de novo quando pode entrar, mais ¼ de I (um quadro que chega na hora, um pouco atrasado, fica no lugar
  dele); se outro chega antes, o mais novo fica no lugar dele. Assim **o último estado de uma mudança sempre entra**, no
  máximo 1,3 I depois (uma tecla, um slide, e a tela parada em seguida).
