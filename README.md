# Lan Mouse Custom

> **Fork pessoal e experimental.** Este repositório é uma versão modificada do
> [Lan Mouse](https://github.com/feschber/lan-mouse), de seus contribuidores
> originais, licenciado sob GPL-3.0-or-later. Modificações © 2026 Gabriel
> Arcanjo. Veja [NOTICE](NOTICE) e [LICENSE](LICENSE). Este fork não é
> endossado pelo projeto original.
>
> A documentação completa do upstream (instalação por distro, dependências,
> Nix, firewall, backends, etc.) foi preservada em
> [README-upstream.md](README-upstream.md). Este README explica **o caso deste
> fork**, o que mudou, o que foi testado e como contribuir.

Lan Mouse é um Software KVM: um conjunto de mouse e teclado controla vários PCs
pela rede local, com o cursor atravessando a borda da tela — parecido com o
Universal Control da Apple ou com dois monitores ligados no mesmo computador.

Eu fiz este fork porque gostava muito do projeto original, mas ele estava há
muito tempo sem contribuições e eu sentia falta de algumas funcionalidades:
**copiar e colar texto e imagens (Ctrl+C / Ctrl+V) entre as máquinas** e um
**frontend repaginado**. Com o tempo, também usei o fork para deixar o handoff
de borda mais fluido no meu próprio setup. Não é um produto, não é uma release
oficial do upstream e não tem a intenção de substituir o projeto original.

---

## Por que eu fiz o fork

### Motivação original

O projeto original sempre foi muito bom, mas estava parado há bastante tempo
sem contribuições. Eu queria adicionar coisas que faziam falta no meu dia a
dia:

- **clipboard de texto e imagens**: Ctrl+C em uma máquina e Ctrl+V na outra,
  incluindo texto simples, HTML e imagens PNG;
- **frontend repaginado**: uma interface mais moderna e rápida (GPUI), no lugar
  da UI antiga.

### Depois: fluidez do handoff no meu setup

Com o fork já em uso, comecei a ajustar o handoff de borda para o meu cenário:
PC principal com **Ubuntu 26.04 (Wayland/GNOME)** e secundário com
**Windows 10/11**. Os sintomas que eu via eram:

- o cursor **travava ou voltava sozinho** logo depois de entrar no outro PC;
- ao cruzar a borda, o cursor **aparecia no centro da borda** (ou na posição
  antiga do Windows) em vez de continuar de onde eu cruzei;
- o **primeiro movimento** depois da travessia às vezes era perdido ou aplicado
  antes do cursor ser posicionado, causando um salto;
- cliques/teclas/scroll logo no início do hand-off podiam ser engolidos;
- a conexão oscilava e, em alguns momentos, os dois PCs mostravam "conectado"
  sem realmente estarem se controlando;
- fechar a janela no Ubuntu matava a conexão/serviço em vez de continuar em
  segundo plano;
- o ping-pong de `Enter`/`Leave` na borda aparecia como travamento no cursor.

Esses ajustes de handoff/rede são melhorias que eu fiz para o meu uso; **não
eram problemas do repositório original**. As mudanças de protocolo são
aditivas e negociadas por capability, para não quebrar peers antigos.

## O que mudou neste fork

### Frontend GPUI repaginado

- Novo frontend **GPUI** (GPU, mais rápido) como padrão, com a interface
  repaginada: dispositivos, rede/descoberta, configurações, status do clipboard
  e emparelhamento.
- O frontend antigo em GTK/libadwaita foi removido; o GPUI é o único
  frontend gráfico (a CLI continua disponível).
- O serviço/daemon e o frontend são processos separados; fechar a janela não
  precisa derrubar o daemon (ver seção de fechamento abaixo).

### Pareamento com código de 6 dígitos

- Quando um PC pede conexão a outro que ainda não o aprovou, **os dois mostram
  o mesmo código de 6 dígitos**: o que recebe, na janela de aprovação; o que
  pediu, na linha do dispositivo ("aguardando aprovação no outro PC — confira
  se ele mostra o código 482 913") e em `lan-mouse cli list`. Códigos iguais
  significam que não há ninguém no meio; diferentes, recuse.
- O código vem das impressões digitais dos dois certificados, então não muda
  o protocolo: o PC que pediu enxerga o certificado do outro durante o
  handshake, mesmo quando é recusado. Se o PC já tinha uma identidade salva e
  outro certificado aparece no endereço dele, nenhum código é mostrado (seria
  convidar a aprovar a máquina errada).

### Clipboard: Ctrl+C / Ctrl+V de texto e imagens

- Sincronização de clipboard entre as máquinas: **texto simples, HTML e imagens
  PNG**.
- Ctrl+C em uma máquina e Ctrl+V na outra funciona quando o clipboard está
  habilitado e as permissões de clipboard foram concedidas.
- Backends: portal XDG (GNOME/KDE), data-control (wlroots), clipboard nativo do
  Windows e seleção CLIPBOARD do X11 (com INCR para payloads grandes).
- Respeita as permissões por direção (`clipboard-read` / `clipboard-write`) e os
  limites de tamanho configuráveis em `[clipboard]`; pode ser desligado com
  `--no-clipboard` ou `lan-mouse cli clipboard enable|disable`.
- Histórico de clipboard/nuvem do Windows e áreas de transferência não
  autorizadas não são sincronizados.

### Copiar e colar arquivos e pastas

- Copie arquivos ou uma pasta inteira no gerenciador de arquivos (Nautilus,
  Explorer) e cole com Ctrl+V no outro PC. O conteúdo vai junto com a cópia,
  criptografado como o resto do clipboard; o outro PC extrai em
  `~/.cache/lan-mouse/received/` (Linux) ou `%LOCALAPPDATA%\lan-mouse\received\`
  (Windows) e o colar copia de lá para a pasta onde você colou. Ficam só as 8
  cópias recebidas mais recentes.
- Limite padrão: **64 MiB por cópia** (`[clipboard] max_files_bytes`, até
  512 MiB). Uma cópia maior não envia os arquivos (só o texto com os caminhos)
  e o log diz por quê. Links simbólicos ficam de fora; dois itens com o mesmo
  nome viram "nome (2)".
- Um pacote recebido nunca escreve fora da pasta dele: caminhos com `..`,
  absolutos, com letra de unidade ou nomes que o Windows recusa (`CON`,
  `nul.txt`...) fazem o pacote inteiro ser rejeitado.
- No Windows, os arquivos recebidos ganham a mesma marca de um download da
  internet (`Zone.Identifier`): o Windows avisa antes de rodar um programa
  recebido e o Office abre documentos no Modo de Exibição Protegido.
- Funciona com o portal do GNOME, com o Wayland data-control (sway, KDE) e no
  Windows (`CF_HDROP`). No X11 só o texto continua sendo compartilhado.
- Os dois PCs precisam desta versão: para um PC mais antigo a cópia vai sem
  os arquivos (ele recusaria a cópia inteira com um formato que não conhece).
- A cópia vai pelo mesmo canal do clipboard (blocos de 1 KiB com confirmação),
  então arquivos grandes demoram: dezenas de MB levam alguns segundos na rede
  cabeada e mais no Wi-Fi. Não há retomada de uma transferência interrompida.

### Caps Lock e Num Lock sincronizados

- Caps Lock e Num Lock viram um estado só entre os PCs conectados: ligar em
  um acende a luz no teclado do outro, nos dois sentidos, em qualquer
  combinação Linux (GNOME, KDE, wlroots, X11) e Windows.
- Quando o mouse passa para o outro PC, vale o estado do teclado que você está
  usando.
- Para sincronizar só o Caps Lock (notebook sem teclado numérico):
  `sync_num_lock = false` no `config.toml`.
- Os dois PCs precisam desta versão; com versões antigas nada muda. Detalhes em
  [DOC.md](DOC.md#keyboard-locks-caps-lock--num-lock).

### Logs da conexão (dos dois PCs)

- Cada PC grava sempre um registro da conexão (`connection.jsonl` na pasta de
  estado do Lan Mouse): os primeiros 3 s de cada handoff dos dois lados
  (quando o movimento foi capturado, enviado e chegou, e os maiores
  buracos), latência e perda do link a cada 10 s, sinal do Wi-Fi, quedas,
  suspensões e reinícios. Só tempos e contagens, nunca o que foi digitado.
- O serviço também grava o próprio log em `service.log`, na mesma pasta
  (`%LOCALAPPDATA%\lan-mouse` no Windows, `~/.local/state/lan-mouse` no
  Linux), com no máximo ~6 MiB. No Windows é o único lugar onde esse log
  fica, e o fim dele vai no relatório de diagnóstico.
- **Configurações → Coletar logs dos dois PCs** (ou
  `lan-mouse-custom cli collect-logs`) salva o relatório deste PC e busca o
  do outro pelo próprio link criptografado, inclusive do Windows, sem
  precisar mandar arquivo. **Abrir pasta dos relatórios** mostra os dois.
- Quando o RTT passa de 10 ms, o card do dispositivo avisa "Rede lenta
  agora": acima disso o cursor no outro PC atrasa, e no Wi-Fi a causa quase
  sempre é a rede (picos de 40–120 ms até o roteador), não o Lan Mouse. Cada
  pico acima de 15 ms fica no registro com o horário (`rtt.spike`).
- **Rede o mais rápida possível pelo próprio software:**
  - os pacotes vão na fila de **voz** do Wi-Fi (DSCP CS6 no Linux, voz no
    Windows), a que menos espera pelo ar, em roteadores antigos e novos;
  - **Manter o Wi-Fi acordado** (Configurações, ligado por padrão): com outro
    PC conectado, um tráfego mínimo constante (~3 KB/s) não deixa o rádio
    dos dois PCs cochilar; no Linux o Lan Mouse também desliga a economia de
    energia do Wi-Fi no perfil da rede (vale a partir da próxima conexão: o
    NetworkManager não aplica isso sem reconectar, e o Lan Mouse nunca
    derruba a rede sozinho). Desligue para comparar ou poupar bateria;
  - o resto depende da rede: cabo em um dos PCs, ponto de acesso fixo
    (BSSID) e, no roteador, WMM ligado, TWT e band steering desligados.
- **Cabo direto entre os dois PCs:** basta ligar o cabo, sem configurar IP.
  O Lan Mouse encontra o outro PC pelo cabo (IPv6 link-local) e passa a
  conexão para ele em poucos segundos, sem desconectar; ao tirar o cabo,
  volta para o Wi-Fi sozinho. No Linux, como não há DHCP num cabo direto e
  o NetworkManager desliga o cabo, o Lan Mouse ativa nesse cabo um perfil
  próprio, "Lan Mouse direct cable" (só IPv6 link-local, sem gateway: a
  internet continua no Wi-Fi). Cabo ligado num roteador não é tocado. O
  perfil é removido ao desinstalar o pacote.
- `scripts/analyze-connection-log.py <arquivos>` junta os dois lados e
  aponta, em cada handoff lento, se foi a mão que parou, o PC que manda
  ou a rede.

### Depois de suspender o notebook

- Suspender um PC (fechar a tampa, Iniciar → Suspender) agora é o mesmo que
  clicar em **Desconectar**, em qualquer sistema: ao acordar nada reconecta
  sozinho; clique em **Conectar**.
  - No Linux (aviso `PrepareForSleep` do logind) e no Windows (aviso de
    suspensão do sistema), o Lan Mouse fecha a conexão pouco antes de dormir,
    ainda com a rede no ar, então o outro PC também desativa o aparelho e o
    **Conectar** funciona em qualquer um dos dois.
  - Sem esse aviso (outro sistema, ou o aviso não chegou), o Lan Mouse
    percebe pelo relógio, ao acordar, que dormiu: desconecta e recusa as
    tentativas do outro PC até você clicar em **Conectar** no PC que dormiu.
- Se a sessão de emulação do GNOME tiver morrido na suspensão, ela é recriada
  sozinha na primeira entrada do outro PC, em vez de deixar o cursor invisível.
- Suspender (ou bloquear a tela) invalida a sessão que o GNOME dá ao Lan Mouse
  para mover o mouse. Antes, o outro PC continuava "conectado" mas nada
  chegava, até clicar em Reativar. Agora a sessão volta sozinha: em 2 s, e
  depois em 5, 10, 30 e 60 s se o GNOME ainda não estiver pronto (sem abrir a
  janela de permissão, que fica lembrada). Uma sessão negada por você continua
  esperando o Reativar.
- Clicar em **Conectar** também religa a captura ou a emulação que tiver
  parado, então reconectar sempre resolve.

### Quando o outro PC desliga ou some

- Desligar, reiniciar ou sair da sessão funciona como a suspensão: pouco
  antes, o Lan Mouse desconecta todos os PCs (aviso `PrepareForShutdown` do
  logind no Linux, `WM_ENDSESSION` no Windows) e o outro PC mostra
  **Desconectado** na hora, sem ficar tentando. Clique em **Conectar** quando
  ele voltar. Reiniciar só o serviço (atualização, `systemctl restart`) não
  conta como desligar e reconecta sozinho.
- Se o PC some sem avisar (queda de energia, cabo puxado, travou), o outro
  mostra **Conectando…** e, depois de 20 s sem nenhuma resposta, passa a
  mostrar **Desconectado** ("o outro PC não responde há …"). O serviço
  continua tentando por trás e reconecta sozinho quando ele voltar; **Conectar**
  tenta de novo na hora. No `cli list` aparece
  `disconnected (peer offline, retrying)`.

### Atualizações pelo próprio app

- Em **Configurações → Atualizações**, o app procura versão nova no GitHub ao
  abrir e a cada 6 horas. Quando há uma, aparece também um aviso na barra
  lateral.
- **Atualizar agora** baixa o instalador, confere o SHA-256 com o
  `SHA256SUMS.txt` da versão e abre o instalador. No Windows ele abre com
  `/KEEPUSERDATA`, então configurações e pareamentos ficam. No Linux, uma
  instalação pelo `.deb` abre o instalador de pacotes do sistema; uma cópia
  instalada à mão abre a página da versão no navegador.
- **Versões estáveis e de teste:**
  - as estáveis se chamam `0.3.0`, `0.3.1`… e aparecem para todo mundo;
  - as de teste (betas) se chamam `0.3.0 beta 1`, `beta 2`… e só aparecem
    com **Receber versões de teste** ligado;
  - o app compara pelo número: a beta 1 vem antes da beta 2, que vem antes da
    0.3.0. Antes de atualizar, ele mostra o resumo do que muda.
- **Como publicar** (Actions → **Release** → *Run workflow*, escolhendo o
  canal):
  - **beta:** publica a próxima beta da versão do `Cargo.toml`;
  - **stable:** publica a versão do `Cargo.toml`, mas só a partir do mesmo
    commit da última beta dela (o que foi testado é o que sai);
  - nada é publicado sem o resumo em `docs/releases/<versão>.md` e sem a CI
    inteira passando no mesmo commit, incluindo os testes do instalador no
    Windows;
  - depois de uma estável, suba o `Cargo.toml` (e o `lan-mouse-gpui/Cargo.toml`
    e o `APPVERSION` do instalador) para a próxima versão antes da próxima beta.
  - Detalhes em [DOC.md](DOC.md#releases).
- Versões de teste antigas (com nome tipo `main-55bea18`) não são de nenhum
  canal: quem está nelas instala a próxima versão à mão uma vez.

### Telas: onde o outro PC fica na mesa

- O botão **Telas** no card do dispositivo abre o desenho dos monitores deste
  PC e do outro, no tamanho real. Arraste o outro PC para o lado onde ele fica;
  ele gruda na borda mais próxima.
- **Proporcional** (o padrão, como sempre foi): saindo no meio desta borda, o
  cursor entra no meio da outra tela, seja qual for o tamanho delas. Conta só
  o trecho da borda coberto pelos monitores que ficam de frente para o outro
  PC: o topo dessa borda leva ao topo da outra, a base à base.
- **Literal**: as telas se encontram exatamente como no desenho, pixel por
  pixel. Arraste o outro PC ao longo da borda para escolher onde; o trecho
  verde é por onde o cursor passa, e além das pontas ele entra na ponta mais
  próxima. Ao arrastar perto de topos, centros ou bases alinhados, ele encaixa.
- Os dois PCs sempre se complementam: ao salvar o Telas num PC (outro PC à
  esquerda, por exemplo), o outro passa a ter este à direita, com o mesmo
  encontro das telas no modo literal. Vale a última mudança feita em qualquer
  um dos dois; um PC desligado na hora se acerta quando conectar. Fica no
  `config.toml` como `position`,
  `edge_mapping = { mode = "literal", offset = 120 }` (o `offset` é onde a
  borda do outro PC começa, em pixels ao longo desta borda) e
  `placement_changed_at` (quando foi mudado).
- Para desenhar o outro PC, os dois precisam desta versão e estar conectados
  (eles trocam os monitores pelo protocolo). Sem isso, o desenho mostra uma
  tela genérica e o modo literal funciona como o proporcional. Detalhes em
  [DOC.md](DOC.md#screen-layout-and-edge-mapping).

### Handoff de borda (melhoria posterior)

- **Coordenada de cruzamento no protocolo.** Peers novos anunciam a capability
  `EDGE_COORDINATE` e enviam `EnterAt { pos, serial, along }`, em que `along` é
  a posição normalizada (0.0 = topo/esquerda, 1.0 = base/direita) do ponto onde
  o cursor cruzou. O receptor posiciona o cursor **exatamente nesse ponto**, em
  vez de no centro da borda. Peers antigos continuam recebendo `Enter` e usando
  o fallback antigo.
- **Âncora exata na borda.** Removemos o recuo fixo de 24 px que fazia o cursor
  "pular" para dentro da tela; o retorno continua protegido por uma margem
  pequena (3 px no libei, 2 px no Windows) para não devolver controle por
  trepidação.
- **Multi-monitor.** No Windows a âncora escolhe o monitor cujo segmento de
  borda contém a coordenada (layouts em L/buracos não caem no vazio); no libei
  a região do monitor é escolhida pela mesma fração.
- **Ordem de arming.** O receptor arma o backend **antes do `Ack` e de
  qualquer input**, então o primeiro delta já parte da posição de entrada. O
  serviço não re-arma depois (isso warpeava o cursor em cima do primeiro
  movimento).
- **Warm-up.** O backend de emulação é criado quando o cliente é ativado, para
  o primeiro cruzamento não pagar o custo de criação (portal/libei/Windows).
- **Leading edge + burst.** O primeiro movimento do hand-off sai imediatamente
  e os primeiros **40 ms** do cruzamento também são enviados sem batching, para
  a entrada não parecer "travada" no Wi‑Fi. Depois disso o coalescing normal
  volta ao lote configurado.
- **Fallbacks por backend.** X11 recebe o warp via `XWarpPointer`; X11 capture
  continua sendo stub (só recebe); macOS é dormente; wlroots usa o caminho
  relativo quando não há posicionamento absoluto.

### Handoff confiável (`Enter`/`Ack`/`Leave`)

- `Enter` com serial + `Ack`, retransmissão e deduplicação.
- Input não é mais transformado em `Enter` durante o handshake: o primeiro
  clique/tecla/scroll não é perdido.
- `Leave(serial)` com serial não-zero para pedidos de retorno, e `Leave(0)`
  como confirmação; peers novos anunciam `SERIALIZED_LEAVE` para o receptor não
  cancelar um capture recém-adquirido com uma confirmação atrasada.
- Retry de `Enter`/`Leave` com orçamento limitado, sem loop infinito.
- `EdgeReturnLatch` no receptor limita os pedidos de retorno por contato com a
  borda.

### Pressão nas bordas do desktop (dock/hot corners)

- O dock do Ubuntu com auto-hide e o "hot corner" do GNOME só aparecem quando o
  ponteiro é **empurrado além** da borda (pressão) — é o que um mouse físico faz
  naturalmente. A injeção absoluta do libei não consegue reproduzir isso: o
  compositor descarta eventos de ponteiro fora da região da tela, então o
  cursor para no último pixel e a barreira de pressão nunca é atingida. Era por
  isso que o dock só abria com o mouse do próprio PC.
- O backend libei agora reenvia esse delta "preso" na borda pelo **dispositivo
  relativo** do EIS, sem abandonar o rastreamento absoluto. O compositor aplica
  o clamp exatamente como faz com input físico e a barreira recebe o empurrão,
  então o dock volta a abrir com o mouse remoto. Vale para as quatro bordas
  (dock embaixo, hot corners etc.); o handoff de retorno continua tendo
  prioridade quando a borda é a de entrada.
- Com **mais de um monitor**, a borda de um monitor pode ficar dentro da caixa
  que envolve o layout: um notebook ao lado de um monitor mais alto, por
  exemplo, tem o fundo (onde fica o dock) acima do fundo do layout. Antes só a
  caixa externa contava como borda, então nesse layout o empurrão nunca virava
  pressão e o dock não abria. Agora qualquer movimento que esbarra na borda de
  um monitor sem outro monitor continuando ali é reenviado como pressão.
- As **barreiras de captura** (que detectam o cursor saindo para o outro PC)
  ficam só nas bordas que têm um PC configurado. Antes havia barreira nas
  quatro bordas, e a de baixo pegava o ponteiro antes do dock: o dock parava de
  abrir depois da primeira captura, com o mouse remoto e com o local. Quando o
  layout muda (um PC trocado de lado) ou um monitor é ligado/desligado, as
  barreiras são trocadas na mesma sessão (`Disable` → barreiras → `Enable`),
  sem o GNOME pedir permissão de novo.
- Isso é testado num GNOME Shell real (headless, isolado da sessão):
  `scripts/gnome-headless.sh --test`, também com o notebook em escala 5/3 e
  com dois monitores desalinhados (veja `docs/testing/real-compositors.md`).
- Para conferir sem o outro PC: `cargo run --example edge_pressure_probe` faz o
  papel do peer (entra pela borda direita e empurra o ponteiro contra a borda
  inferior por ~2 s, movendo o cursor de verdade). O dock tem que aparecer.
- Os frames injetados pelo libei usam o relógio `CLOCK_MONOTONIC` do sistema,
  como a especificação pede; antes contavam a partir da criação do backend, o
  que quebraria gestos de borda baseados em tempo em compositores que usam o
  horário do frame.

### Trocar de PC sem passar pela borda

| Como | Faz |
|---|---|
| **AltGr + Shift Direito** (apertar os dois e soltar, sem nada no meio) | enquanto controla um PC: vai para o próximo; depois do último, volta para este |
| **AltGr + Shift Direito + 1 … 9** | vai direto para aquele PC (na ordem de `lan-mouse cli list`) |
| **AltGr + Shift Direito + 0** | volta para este PC |
| `lan-mouse cli go <id ou nome>` / `lan-mouse cli home` | o mesmo, de um terminal ou de um atalho do sistema |
| botão **Ir para este PC** no cartão do dispositivo | o mesmo, pela janela |

- Os atalhos com AltGr funcionam enquanto o teclado deste PC controla outro
  (é quando o lan-mouse recebe todas as teclas). AltGr é o Alt da direita em
  teclados sem AltGr. O outro PC recebe AltGr e Shift (só modificadores), mas
  nunca o dígito do atalho; AltGr+letra e Shift+1 continuam digitando normal.
- Para ir de **este** PC para outro pelo teclado, crie um atalho do sistema que
  rode `lan-mouse-custom cli go <nome>`. No GNOME: Configurações → Teclado →
  Atalhos personalizados. No Windows: um atalho (`.lnk`) para
  `lan-mouse.exe cli go <nome>` com uma tecla de atalho nas propriedades.
- Como funciona: no Windows a captura começa direto. No GNOME (e no sway/X11)
  a captura só pode começar numa barreira de borda, então o lan-mouse leva o
  próprio cursor até a borda daquele PC (movimento injetado, ~7500 px/s), a
  barreira dispara e daí em diante é um handoff normal; o resto do empurrão
  não chega ao outro PC.

### Saída de emergência

- Enquanto o teclado e o mouse deste PC controlam outro, **segurar o Shift
  Direito sozinho por 3 segundos** e soltar traz o controle de volta, sempre.
  Diferente do atalho configurável (`release_bind`, Ctrl+Shift+Super+Alt por
  padrão), este não muda nem pode ser desligado: serve para nunca ficar sem
  controle do próprio PC quando o outro para de responder. Só dispara se nada
  mais for apertado no meio, então Shift+letra e arrastar com Shift não contam.

### Windows: janelas de administrador

- O Windows não deixa um programa comum mandar teclado e mouse para janelas
  que rodam como administrador (Gerenciador de Tarefas, instaladores, Regedit,
  terminal "como administrador"): controlado pelo outro PC, cliques e teclas
  nessas janelas eram descartados. O instalador agora tem a opção **Control
  administrator windows** (marcada por padrão): o Lan Mouse inicia no logon por
  uma tarefa agendada com o privilégio mais alto do usuário, sem pedido do UAC,
  e passa a controlar essas janelas. Desmarcada (ou se a tarefa não puder ser
  criada), volta ao atalho da pasta Inicializar, sem privilégio. A tela de
  bloqueio e o Ctrl+Alt+Del continuam fora do alcance de qualquer programa.

### Rede e lag (ajustes para o meu setup)

Estas melhorias foram feitas para o meu uso; **o upstream não tinha esses
problemas**:

- Coalescing de movimento (agrupa deltas de poucos ms em um datagrama) para
  reduzir pacotes no Wi-Fi.
- Reconexão com backoff, timeouts e métricas de RTT/jitter/loss no frontend.
- Correções de pacing do clipboard e de eventos de alta frequência.

### Fechar a janela mantendo o serviço

- No Ubuntu, fechar a janela (X) agora encerra apenas o frontend; o daemon e a
  conexão continuam rodando (contrato de exit code 3). O app pode ser reaberto
  pelo atalho sem derrubar o peer.
- O serviço pode rodar como serviço de usuário do systemd
  (`lan-mouse-custom.service`), separado da janela.

### Compatibilidade

- Todas as mudanças de protocolo são **capability-gated**; peers antigos
  ignoram os bits novos e mantêm o comportamento anterior.
- `PROTO_VERSION` continua 1; nenhum layout existente foi quebrado.

## Status de teste (importante)

Este fork foi testado **somente** nestas combinações:

| Máquina principal (host) | Máquina secundária | Status |
|---|---|---|
| Ubuntu 26.04 (Wayland/GNOME) | Windows 10 | testado |
| Ubuntu 26.04 (Wayland/GNOME) | Windows 11 | testado |

Outras combinações **não foram validadas** por mim:

- Windows ↔ Windows;
- Linux ↔ Linux (Wayland/libei/layer-shell);
- X11 como host (capture X11 é stub neste fork — só recebe);
- macOS (código dormente);
- wlroots/Sway/Hyprland como receptor (fallback relativo, sem posicionamento
  absoluto de entrada);
- múltiplos monitores/DPI misto em todas as combinações (há testes unitários de
  mapeamento, mas falta validação real).

Se você usa outra combinação e quiser testar, ótimo — é exatamente para isso
que o fork está público. Só não trate como suporte oficial.

## Como testar

1. Baixe a release mais recente em
   [Releases](https://github.com/gabriel-07a/lan-mouse-custom/releases).
   As versões de teste aparecem marcadas como *Pre-release*.
   Há artefatos para Linux (`.tar.gz`, `.deb`) e Windows (`.zip` e instalador
   `lan-mouse-custom-setup-x86_64.exe`), além de `SHA256SUMS.txt`.
2. Instale/extraia os binários e abra o app nas duas máquinas.
3. Adicione o outro PC como cliente (hostname ou IP), escolha a posição da tela
   e autorize o certificado. Um nome de computador sem domínio (por exemplo
   `DESKTOP-ABC`) que o sistema não resolve é tentado de novo como
   `DESKTOP-ABC.local` (mDNS), que é como Windows e macOS se anunciam na rede
   local.
   Arrastar algo (botão do mouse segurado) até a borda mantém o cursor neste
   PC até soltar o botão — também quando o arraste é feito na tela do outro PC
   com o mouse deste e volta até a borda de entrada (vale a opção do PC onde
   o arraste acontece); com `drag_across = "cross"` no `config.toml` (ou
   `lan-mouse cli drag-across cross`, ou o botão nas Configurações) o arraste
   termina na borda e o cursor atravessa. No sway/wlroots o arraste sempre
   fica (limitação do Wayland).
   No Windows, **Configurações → Aceleração do mouse do Windows no outro PC**
   (ou `lan-mouse cli windows-acceleration on`, ou
   `windows_pointer_acceleration = true` no `config.toml`) faz o cursor do
   outro PC seguir a aceleração do próprio Windows ("Aprimorar precisão do
   ponteiro"): um movimento rápido anda lá o mesmo que andaria aqui.
   Experimental, desligado por padrão; deixe desligado com mesa digitalizadora
   ou Área de Trabalho Remota.
4. Cruze a borda nos dois sentidos, em alturas diferentes (10%, 50%, 90%).
5. Se algo estranhar, rode com log de debug:
   ```sh
   LAN_MOUSE_LOG_LEVEL=debug lan-mouse
   ```
   e procure as linhas `handoff:` — elas mostram a coordenada de entrada, o
   tempo até o primeiro movimento e o caminho de retorno.

### Build a partir do código

```sh
cargo build --release
cargo build --release --manifest-path lan-mouse-gpui/Cargo.toml
```

Os dois binários (`lan-mouse` e `lan-mouse-gpui`) precisam ficar lado a lado.
Dependências por distro, Nix, firewall e instalação manual estão em
[README-upstream.md](README-upstream.md).

## Como contribuir

Contribuições são bem-vindas, principalmente:

- **testes em outras combinações de SO** (Windows ↔ Windows, Linux ↔ Linux,
  X11, wlroots);
- **relatos de handoff** com versão do SO, versão/commit do fork, tipo de
  conexão (cabo/Wi-Fi) e o trecho do log com as linhas `handoff:`;
- correções de posicionamento em multi-monitor/DPI misto;
- resiliência a perda de pacotes no movimento (redundância/sequência);
- testes de clipboard (texto, HTML, imagens) e do frontend GPUI;
- documentação e melhorias de acessibilidade.

Antes de abrir PR:

```sh
cargo fmt --check
cargo test --workspace
cargo clippy --workspace --all-targets --all-features
```

Regras do fork:

- mudanças de protocolo devem ser aditivas ou gated por capability;
- não quebrar peers antigos (upstream e builds anteriores do fork);
- manter o escopo: o foco é handoff de borda fluido e confiável;
- um PR por assunto, com teste proporcional e descrição do cenário testado.

Abra uma issue em
[github.com/gabriel-07a/lan-mouse-custom/issues](https://github.com/gabriel-07a/lan-mouse-custom/issues)
com o template informal: **o que aconteceu, em quais SOs, o que você esperava e
os logs**. Se for uma combinação que eu não tenho, eu provavelmente vou pedir
ajuda para validar.

### Cursor escondido no PC de origem (GNOME Wayland)

- Em GNOME Wayland, um cliente comum não consegue esconder o cursor global.
  O app instala automaticamente uma extensão opcional do GNOME Shell em
  `~/.local/share/gnome-shell/extensions/lan-mouse-cursor@lan-mouse-custom/`
  e habilita o UUID em `org.gnome.shell enabled-extensions`.
- A extensão esconde o cursor enquanto o serviço mantém o heartbeat
  `$XDG_RUNTIME_DIR/lan-mouse/cursor-hide` (captura de saída ativa). Se o
  serviço cair, o heartbeat expira em 3 s e o cursor volta.
- **É preciso sair e entrar na sessão uma vez** depois da instalação; o
  Wayland não carrega extensões novas em tempo real. O app mostra um aviso
  quando esse logout é necessário.
- Em layer-shell (Sway/Hyprland) o cursor já é escondido pelo grab; X11 usa o
  caminho nativo quando disponível.

## Limitações conhecidas

- **Windows**: o cursor pode ficar invisível quando não há mouse real conectado
  (limitação do backend); UIPI/secure desktop não é contornado.
- **X11**: capture não implementado neste fork; a máquina X11 só recebe input.
- **macOS**: código dormente, não testado.
- **wlroots**: entrada por coordenada usa fallback relativo quando o compositor
  não oferece posicionamento absoluto.
- **Perda de pacotes**: movimento ainda é delta puro; perda de um datagrama pode
  causar um pequeno engasgo. Redundância/sequência ficou como trabalho futuro.
- **Portal/GNOME**: a primeira captura pode pedir permissão; o token é
  persistido quando o portal permite.
- Este fork é **experimental**; releases de teste podem ser regeradas a
  qualquer momento.

## Clean install, reset and uninstall

O fork mantém o comportamento do upstream: atualizar um pacote **preserva** os
dados do usuário (devices, permissões, certificados, audit log e tokens de
consentimento); uma instalação limpa não deve ressuscitar dados antigos. Os
caminhos exatos por SO estão em
[docs/audit-fresh-install.md](docs/audit-fresh-install.md).

- **Windows installer**: detecta restos em `%LOCALAPPDATA%\lan-mouse` e
  `%APPDATA%\lan-mouse` e renomeia para `lan-mouse.bak-<time>` em vez de apagar.
  Opções: `/KEEPUSERDATA` (não mexe), `/CLEANUSERDATA` (limpa com backup) e
  `/PURGEUSERDATA` (remove de vez). O instalador é o
  `lan-mouse-custom-setup-x86_64.exe` das releases.
- **Linux**: `scripts/install-clean.sh --dry-run` / `--yes` / `--purge` instala
  os binários e limpa os dados do app com backup (quando aplicável).
- **CLI**: `lan-mouse --reset-config` move os diretórios do app para um backup
  `lan-mouse.bak-*`; use `lan-mouse --reset-config --purge` para apagar de vez
  (com cuidado) e `--dry-run` para só listar o que seria movido/removido.

Para o passo a passo completo (incluindo o que cada opção apaga), veja a seção
correspondente em [README-upstream.md](README-upstream.md#clean-install-reset-and-uninstall).

## Licença e créditos

- Projeto original: [Lan Mouse](https://github.com/feschber/lan-mouse), de seus
  contribuidores, sob GPL-3.0-or-later.
- Este fork: modificações © 2026 Gabriel Arcanjo, também sob
  GPL-3.0-or-later. Veja [NOTICE](NOTICE) e [LICENSE](LICENSE).
- O upstream não endossa este fork; bugs específicos das minhas mudanças devem
  ser reportados **aqui**, não no repositório original.

---

## English summary

This is a personal, experimental fork of
[Lan Mouse](https://github.com/feschber/lan-mouse). I created it because the
upstream project had been without contributions for a long time and I wanted
features it was missing: cross-machine clipboard copy/paste (text, HTML, PNG)
and a redesigned GPUI frontend. Later I also improved the edge-crossing hand-off
between two PCs so it feels like moving between two monitors.
It is only tested on **Ubuntu 26.04 (Wayland/GNOME) + Windows 10/11**; other OS
combinations are untested. The upstream documentation is preserved in
[README-upstream.md](README-upstream.md). Testers and contributors are welcome:
please open an issue with your OS versions, connection type and the `handoff:`
debug logs. Licensed GPL-3.0-or-later; see [NOTICE](NOTICE).
