# Simulador de mesa (`desk_sim`)

Testa o handoff do cursor e o Ctrl+C/Ctrl+V entre PCs **sem mexer no mouse,
sem segundo PC e sem portal/hooks do SO**. Roda com `cargo test` em poucos
segundos e usa o código real do serviço.

Código: [`src/desk_sim/`](../../src/desk_sim/). Cenários:

- [`scenarios.rs`](../../src/desk_sim/scenarios.rs): handoff básico;
- [`os_scenarios.rs`](../../src/desk_sim/os_scenarios.rs): handoff com as
  manias de GNOME e Windows;
- [`settings_scenarios.rs`](../../src/desk_sim/settings_scenarios.rs): o que se
  muda na janela (porta, endereço, permissões, clipboard) chegando ao serviço;
- [`clipboard_scenarios.rs`](../../src/desk_sim/clipboard_scenarios.rs):
  copiar e colar texto, imagem e cópias com vários formatos.

## Para que serve

A maior parte dos bugs recorrentes do catálogo ([regressions.md](regressions.md):
R-01, R-03, R-15, R-16, R-23, R-25, os loops de `LeaveAt`) está na lógica de
quem controla o cursor, quando devolve e em que ponto entra. Essa lógica é
independente do SO. Antes, a única forma de ver o comportamento de ponta a
ponta era abrir dois PCs e arrastar o mouse até a borda.

O simulador faz esse teste manual automaticamente: monta uma "mesa" com PCs
virtuais, move um mouse simulado, copia e cola, e verifica o que uma pessoa
veria olhando os monitores: em que tela o cursor está, em que posição e o que
um Ctrl+V cola.

## Como funciona

```
 Desk::move_mouse                                   ScreenState de B (x, y)
       │                                                    ▲
 [SimCapture] → Service A (real) ──DTLS loopback──► Service B (real) → [SimEmulation]
       ▲                                                    │
 ScreenState de A (x, y)  ◄────────── LeaveAt ──────────────┘

 Desk::copy ─► clipboard em memória de A ─► ClipboardTask A (real) ══► ClipboardTask B (real) ─► clipboard de B ─► Desk::paste
```

| Peça | Máquina real | Simulador |
|---|---|---|
| Mouse | a mão do usuário | `Desk::move_mouse`: deltas de 4 px a cada 1 ms (mouse de 1000 Hz) |
| Monitor e cursor | tela física | `ScreenState`: largura, altura e posição do cursor |
| Backend de captura | libei, layer-shell, hooks do Windows | `SimCapture`: barreiras nas bordas da tela virtual |
| Backend de emulação | libei, wlroots, `SendInput` | `SimEmulation`: move o mesmo cursor e detecta o retorno pela borda |
| Clipboard do sistema | portal, Wayland, X11, Windows | `SharedClipboard` em memória, um por PC |
| Manias do SO | o próprio SO | `Personality`: `baseline`, `gnome`, `windows` |
| Rede | DTLS/UDP entre PCs | **DTLS/UDP real** em `127.0.0.1`, porta livre |
| `Service`, `CaptureTask`, listener, conexão, guards, `ReturnHandoff`, `ClipboardTask`, sync de clipboard | código real | **o mesmo código real** |

Cada PC roda o `Service` completo dentro do processo de teste, com a própria
pasta temporária (config, certificado, audit, socket IPC). O serviço sobe com
[`ServiceOptions`](../../src/service.rs) `isolated: true` e com backends
injetados, o que significa:

- sem beacon de discovery UDP, que anunciaria o teste na sua rede;
- sem o arquivo de cursor-hide do GNOME, que esconderia o **seu** cursor de
  verdade enquanto o teste roda;
- **sem portal de clipboard**: o clipboard é em memória. Com o backend real,
  cada PC simulado abria a janela "Área de trabalho remota" do GNOME na sua
  tela (veja [Popups do portal](#popups-do-portal-área-de-trabalho-remota));
- `trusted_ips = ["127.0.0.1"]`, então não aparece prompt de pareamento.

Os backends falsos entram pelas fábricas `CaptureFactory`, `EmulationFactory`
e `ClipboardFactory` (`src/capture.rs`, `src/emulation.rs`, `src/clipboard.rs`)
e por `InputCapture::from_backend` / `InputEmulation::from_backend`. A captura e
a emulação de um mesmo PC compartilham um `ScreenState`, como numa máquina
real, onde os dois backends mexem no mesmo cursor.

### O contrato das telas falsas (`Personality::baseline`)

- **Captura:** o movimento local move o cursor. Se o cursor passa de uma borda
  com barreira, sai `BeginAt(along)` (`along` = posição normalizada ao longo da
  borda, de 0.0 a 1.0). A partir daí, o movimento local vira `Input` para o
  peer e o cursor local fica parado até `release`/`release_at`. O `release_at`
  recoloca o cursor na borda, na coordenada de retorno.
- **Emulação:** `begin_remote_control(edge, along)` coloca o cursor no ponto de
  cruzamento (no centro da borda se não vier coordenada). O movimento injetado
  é limitado à tela. Empurrar para além da borda de entrada dispara o pedido de
  retorno, com o mesmo throttle dos trackers reais (250 ms, no máximo 3 por
  contato).

### Manias de SO (`Personality`)

Cada campo descreve o que o backend do SO **entrega para o lan-mouse**, então
o que está sendo testado são os guards do próprio serviço. Os números vêm de
traces reais ([handoff-bidirectional.md](../analysis/handoff-bidirectional.md)
§4.2 e os modelos em `src/capture/qa_bidirectional.rs`).

| Personalidade | Lado | Mania |
|---|---|---|
| `gnome()` | origem | **backswing de ativação**: logo depois do `BeginAt`, o compositor manda -2 px e -5 px de volta |
| `gnome()` | origem | **backswing pós-movimento**: depois do primeiro movimento do usuário, mais -17 px de volta |
| `gnome()` | receptor | **`Begin` com jitter**: enquanto o peer dirige, o movimento injetado a até 2 px de uma borda com barreira faz o portal de captura reportar `Begin` ali (no máximo um a cada 25 ms) |
| `windows()` | receptor | **cruzamento injetado visto pela captura**: os hooks enxergam o movimento injetado, então passar da borda de entrada gera um `Begin` de captura além do `EdgeReturn` da emulação |

Uso: `.personality("A", Personality::gnome())`. Cada mania que dispara aparece
no `report()` como `Quirk("...")`.

## Rodar

```sh
cargo test --lib desk_sim                       # todos os cenários
cargo test --lib desk_sim::os                   # só os cenários com manias de SO
cargo test --lib desk_sim::clipboard            # só clipboard

# com os logs do serviço e da tela virtual
LAN_MOUSE_LOG_LEVEL=debug cargo test --lib desk_sim -- --nocapture
```

O módulo só compila em testes Unix (`#[cfg(all(test, unix))]`, por causa do
socket IPC por caminho).

## Escrever um cenário

```rust
#[tokio::test(flavor = "current_thread")]
async fn meu_cenario() {
    init_log();
    LocalSet::new()                 // os serviços usam spawn_local
        .run_until(async {
            let desk = Desk::builder()
                .pc("A", 1920, 1080)                 // o primeiro PC tem o mouse
                .pc("B", 2560, 1440)
                .place("B", Position::Right, "A")    // B fica à direita de A
                .personality("A", Personality::gnome())
                .personality("B", Personality::windows())
                .start()                             // sobe tudo e espera o link
                .await;

            desk.move_mouse(1200.0, 0.0).await;      // empurra para a direita
            desk.wait_focus("B").await;              // o cursor apareceu em B?
            desk.move_mouse(-1500.0, 0.0).await;     // volta
            desk.wait_focus("A").await;

            desk.copy_text("A", "olá");              // Ctrl+C em A
            desk.wait_paste("B", &texto("olá")).await; // Ctrl+V em B cola "olá"?
        })
        .await;
}
```

### API

| Chamada | O que faz |
|---|---|
| `Desk::builder().pc(nome, w, h)` | adiciona um PC com um monitor. O primeiro é o PC da "mão". |
| `.place(alvo, lado, de)` | `alvo` fica em `lado` de `de`, igual ao que se configura na GUI (vira um `[[clients]]` em `de`) |
| `.personality(pc, Personality::gnome())` | manias de SO do PC (padrão: `baseline`) |
| `.config(pc, toml)` | TOML extra no `config.toml` do PC, em tabelas inteiras (ex.: `[clipboard]\nmax_image_bytes = 65536`) |
| `.hand(Hand { step_px, interval })` | ritmo do mouse (padrão: 4 px a cada 1 ms) |
| `.untrusted()` | loopback não é pré-confiável: um PC novo precisa ser aprovado, como entre máquinas reais |
| `.discoverable()` | cada PC responde às sondas de descoberta numa porta própria (`pc(nome).discovery_port`), sem anunciar na rede real |
| `.locks(pc, bits)` | Caps/Num Lock do PC antes de o serviço subir (a primeira leitura é linha de base, não mudança) |
| `.top_config(pc, toml)` | chaves de topo do `config.toml` (ex.: `sync_num_lock = false`) |
| `.start().await` | sobe os serviços e espera todo link configurado ficar `alive` (até 10 s) |
| `move_mouse(dx, dy)` / `move_mouse_on(pc, dx, dy)` | move o mouse físico do PC da mão / de outro PC |
| `focus()` / `focus_from(pc)` | `Focus::On(pc)` = onde o cursor está visível; `Focus::Lost` = o PC da mão está capturado mas ninguém está sendo dirigido (o bug do "cursor sumiu") |
| `wait_focus(pc)` / `wait_focus_from(mão, pc)` | espera o foco chegar (até 5 s) |
| `copy(pc, snapshot)` / `copy_text(pc, texto)` / `copy_image(pc, png)` | Ctrl+C no PC |
| `key_tap_on(pc, tecla)` | o usuário toca uma tecla no teclado do PC; se o PC está capturando, a tecla vai para o peer |
| `pc(nome).locks()` / `.state().injected_lock_taps` | Caps/Num Lock do PC / quantas teclas de trava a emulação injetou |
| `pc(nome).ipc_socket()` | socket do IPC do PC, para falar com o serviço como a GUI (`connect_async_at`) |
| `paste(pc)` | o que um Ctrl+V no PC colaria agora |
| `wait_paste(pc, &esperado)` | espera o Ctrl+V do PC colar exatamente `esperado` (até 10 s) |
| `wait_until(descrição, timeout, cond)` | espera uma condição qualquer |
| `hold(descrição, duração, cond)` | garante que `cond` se manteve durante todo o intervalo (pega flapping e ping-pong) |
| `cursor(pc)` | posição do cursor na tela do PC |
| `pc(nome).capture_begins()` / `.remote_begins()` | quantas vezes o PC capturou / foi dirigido |
| `pc(nome).last_return()` / `.last_edge_return()` | onde o último release recolocou o cursor / a coordenada do último pedido de retorno |
| `pc(nome).clipboard.applied()` | cópias vindas de peers que o PC gravou no clipboard |
| `pc(nome).state()` | `ScreenState` completo, incluindo `log` com todos os `ScreenEvent` |
| `report()` | estado de todos os PCs, clipboard, últimos eventos com tempo, links e pasta de arquivos |
| `.impaired(Impairment)` + `network_down(bool)` | põe um relé entre os PCs (perda, jitter, duplicação) e derruba/volta a rede entre eles |
| `restart(pc)` | fecha o serviço como o Sair da bandeja (`Shutdown` pelo IPC) e sobe de novo com o que ele salvou (atualização, reinício do app ou do PC) |
| `reinstall(pc)` | apaga config e certificado e sobe como instalação nova, na mesma porta: identidade nova que não conhece ninguém (SO reinstalado, o outro SO de um dual boot) |

Toda espera tem prazo; não há `sleep` para sincronizar. Quando um prazo
estoura, a mensagem de pânico já traz o `report()`.

### Cuidado 1: o movimento é assíncrono

O movimento sai do PC A, passa pela rede e chega em B um pouco depois. Ler o
cursor de B logo depois de `move_mouse` pode pegar o valor no meio do caminho.
Compare com o que o próprio sistema registrou: por exemplo,
`last_edge_return()` em B é a coordenada que B mandou de volta, e
`last_return()` em A é onde A recolocou o cursor.

### Cuidado 2: "não aconteceu" precisa de tempo para acontecer

Um teste do tipo "isto **não** pode chegar em B" só vale se, sem a proteção,
aquilo chegaria dentro da janela do `hold`. O primeiro teste de limite de
imagem usava 9 MB com o limite padrão de 8 MB e passava mesmo com **todas** as
checagens de tamanho desligadas: 9 MB em pedaços de 1 KiB não terminam de
transferir em 800 ms. A versão atual configura um limite de 64 KiB e usa uma
imagem de 100 KiB, que chegaria rápido se não fosse barrada. Antes de confiar
num teste negativo, quebre a proteção e veja o teste falhar.

## Lendo uma falha

Exemplo ilustrativo do formato (não é de uma execução real):

```
desk-sim: timed out after 5s waiting for: A's cursor on A
focus: Lost
  A [gnome] 1920x1080 cursor=(1919, 540) captured=Some(Right) remote_edge=None ...
    clipboard: Text "olá" (applied from peers: 0)
    +   812 ms  CaptureBegin { edge: Right, along: 0.5 }
    +   812 ms  Quirk("activation backswing")
    client Right:41237 active=true alive=true addr=Some(127.0.0.1:41237) error=None
    files: /tmp/lan-mouse-test-XXXX
  B [windows] 2560x1440 cursor=(0, 719) captured=None remote_edge=None ...
    +   815 ms  RemoteBegin { edge: Left, along: Some(0.5) }
    +  1290 ms  EdgeReturn { edge: Left, along: 0.5 }
    +  1291 ms  RemoteEnd
```

Nesse exemplo, B pediu o retorno e encerrou o controle remoto, mas A continuou
capturado. O bug está no caminho `LeaveAt` → captura de A. Rode de novo com
`LAN_MOUSE_LOG_LEVEL=debug ... -- --nocapture` para ver os logs `handoff:` dos
dois serviços intercalados.

## Cenários atuais

### Handoff básico (`scenarios.rs`)

| Cenário | O que garante |
|---|---|
| `cross_to_the_right_and_back` | entra em B na altura proporcional (1080 → 1440), volta para A na borda certa e na altura em que saiu de B, sem ping-pong por 500 ms |
| `repeated_round_trips_stay_clean` | 5 idas e voltas seguidas sem acumular estado (serials, guards, retornos pendentes) |
| `cross_upwards_and_back_with_a_slow_hand` | layout vertical (bordas de cima e de baixo), mão lenta de 1 px por evento |
| `the_return_goes_to_the_peer_that_drives` | 3 PCs (A \| B \| C), A e C dirigem B um de cada vez. Cada volta vai para quem estava dirigindo, e o outro não é puxado |

### Manias de SO (`os_scenarios.rs`)

| Cenário | O que garante |
|---|---|
| `gnome_to_windows_rests_at_the_border_without_churn` (e as outras 3 combinações) | o usuário cruza 4 px e para: o cursor fica em B por 600 ms, volta para A uma vez só, B nunca passa a dirigir A e a captura de B não fica presa |
| `mixed_round_trips_stay_clean` | 4 idas e voltas GNOME → Windows sem acumular estado |
| `a_gnome_receiver_returns_with_the_coordinate` | receptor GNOME, depois de 500 ms em B: o usuário encosta na borda de entrada, o portal de captura dispara o take-back e A recebe o cursor na altura em que ele saiu de B (R-27, veja abaixo) |

### Clipboard (`clipboard_scenarios.rs`)

| Cenário | O que garante |
|---|---|
| `copied_text_pastes_on_the_other_pc_in_both_directions` | texto com acentos e emoji vai de A para B e de B para A (B só tem a sessão de entrada de A) |
| `copied_image_pastes_byte_for_byte` | imagem de 700 KiB (cerca de 700 pedaços na rede) chega idêntica |
| `a_rich_copy_keeps_every_format` | uma cópia com texto + HTML + PNG chega com todos os formatos |
| `the_latest_copy_wins` | duas cópias seguidas (imagem e depois texto): cola a última, mesmo correndo com a transferência da primeira |
| `the_receiver_refuses_an_image_over_its_limit` | o receptor recusa uma imagem acima do próprio limite, mantém o que tinha, e a cópia seguinte passa normalmente |
| `the_sender_does_not_offer_an_image_over_its_limit` | o emissor nem oferece uma imagem acima do próprio limite, e a cópia seguinte passa normalmente |

### Teclado e mouse (`input_scenarios.rs`)

Regra: aconteça o que acontecer com uma tecla ou um botão pressionado, nada
fica preso em nenhum dos PCs, e o que é digitado ou clicado chega uma vez,
completo e em ordem. São 16 cenários em 4 pares de SO (GNOME → Windows,
Windows → GNOME, Windows → Windows, GNOME → sway):

- cada um dos 8 modificadores seguro ao cruzar e solto no outro PC, e o
  contrário (pressionado lá, solto em casa);
- cada botão do mouse, duplo clique, roda, repetição de tecla, digitação
  rápida com atalhos no meio;
- tudo seguro quando: uma rajada de perda engole as solturas, a rede cai, um
  dos programas fecha, o link é desligado, o atalho de voltar ou o de soltar é
  usado, ou a soltura acontece onde ninguém vê (Ctrl+Alt+Del).

`ScreenState::app_keys` guarda as teclas que os apps do PC acreditam estar
pressionadas, digitadas ali ou injetadas; `Desk::stuck_inputs` compara com o
que alguém segura de fato. O `random_walk.rs` também segura teclas durante as
travessias. A regra de que a soltura de uma tecla pressionada antes da captura
chega ao SO local é um contrato do simulador: quem prova que o hook real a
cumpre é `tests/windows_input.rs`.

### Caps Lock / Num Lock (`lock_scenarios.rs`)

Cada PC guarda o estado das travas como o SO: a tecla local alterna, e a tecla
injetada pela emulação também. O serviço lê esse estado pelo mesmo gancho
(`ServiceOptions::lock_reader`) em que os leitores do Linux e do Windows
entram.

| Cenário | O que garante |
|---|---|
| `caps_lock_on_one_pc_lights_the_other_and_back` | Caps em A acende em B (uma injeção só) e o eco não volta; depois de B para A |
| `num_lock_syncs_both_ways_without_touching_caps_lock` | Num Lock nos dois sentidos, sem mexer no Caps |
| `a_lock_key_typed_while_controlling_the_peer_lights_both_keyboards` | Caps digitado em A enquanto controla B: vai para B e A acompanha |
| `a_captured_lock_key_that_also_toggles_this_pc_toggles_the_peer_once` | origem GNOME (a tecla capturada também alterna A): B alterna uma vez só (R-29) |
| `a_lock_typed_on_the_peer_survives_leaving_and_returning` | Caps e Num trocados em B continuam iguais ao voltar para A e entrar em B de novo (R-28) |
| `two_quick_presses_on_the_peer_cancel_out` | dois toques seguidos terminam como começaram, com origem GNOME ou não |
| `a_lock_key_on_the_controlled_pcs_own_keyboard_reaches_the_controller` | Caps no teclado do próprio B, enquanto A o controla: A acompanha |
| `lock_sync_works_when_the_other_pc_controls` | o mesmo com B controlando A |
| `the_controlling_keyboard_wins_the_handoff` | estados divergentes: na passagem do mouse vale o de quem controla; passagens com estados iguais não injetam nada |
| `num_lock_stays_local_when_its_sync_is_disabled` | `sync_num_lock = false`: o PC não aplica nem envia Num Lock, e o Caps continua sincronizando |

### Aba Network (`network_scenarios.rs`)

Fala com o serviço pelo IPC, com as mesmas requisições da GUI.

| Cenário | O que garante |
|---|---|
| `a_device_added_from_the_network_page_without_a_name_connects` | sondar B, `AddClient` com o endereço da varredura e sem nome, aprovar em B (`RespondPending`), conectar e passar o mouse |
| `a_device_added_from_the_network_page_with_an_unresolvable_name_connects` | o mesmo com um nome que nunca resolve (RFC 6761), como o nome de um Windows numa rede sem resolução local; o cliente leva esse nome |
| `the_scan_reports_the_port_and_identity_add_needs` | a sonda devolve porta, impressão digital e nome; uma porta sem beacon não é oferecida |

### Permissões (`permission_scenarios.rs`)

A escolha feita em um PC passa pelo serviço real; o que se confere é se o
mouse, o teclado e o clipboard do outro ainda entram.

| Cenário | O que garante |
|---|---|
| `denying_the_pc_that_drives_this_one_throws_it_out_for_good` | negar no meio do controle: o cursor volta, nada fica pressionado, e o PC não entra nem com Connect nem depois de reiniciar |
| `a_timed_deny_ends_by_itself` | a negação com prazo vale até o fim e acaba sozinha |
| `taking_the_keyboard_away_applies_to_the_live_link` | tirar o teclado vale na sessão aberta, e devolver também |
| `switching_incoming_control_off_drops_the_link_until_it_is_on_again` | sem permissão de entrada nada chega, nem com Connect |
| `switching_outgoing_control_off_only_stops_that_direction` | proibir a saída não afeta o outro sentido |
| `a_device_without_clipboard_write_cannot_change_this_clipboard` | só leitura do clipboard: a cópia do outro PC nunca substitui a deste |
| `a_session_grant_ends_with_the_session` | "só desta vez": não é gravada e acaba com a sessão (R-31, R-32) |
| `the_pairing_window_takes_one_device_with_its_permissions` | a janela aceita um PC, com as permissões dela, fecha e mostra quem entrou (R-33) |
| `importing_a_policy_that_denies_a_device_throws_it_out` / `denying_a_device_in_the_config_file_throws_it_out` | política trocada vale para a sessão aberta (R-30) |
| `importing_a_policy_applies_the_outgoing_direction` | idem para a saída |
| `a_broken_policy_file_changes_nothing` | arquivo inválido: avisa e mantém tudo |

### Conexões (`connection_scenarios.rs`)

Situações reais de conexão. Cada uma confere o que o usuário vê: se o link
volta sem clique (ou fica fora quando deve), onde está o cursor, que nada
ficou pressionado e que o mouse atravessa depois.

| Cenário | O que garante |
|---|---|
| `restarting_the_other_pc_reconnects_by_itself` | o app do outro PC reinicia: o link volta sozinho |
| `restarting_the_pc_with_the_mouse_reconnects_by_itself` | o mesmo com o PC do mouse |
| `two_restarts_in_a_row_reconnect` | dois reinícios seguidos: sessões meio abertas do primeiro não barram o segundo |
| `restarting_the_driven_pc_gives_the_cursor_back` | o PC controlado reinicia com o mouse nele: o cursor volta para o PC do mouse, nada preso |
| `a_short_network_blip_needs_no_click` | meio segundo sem rede (troca de ponto de acesso) |
| `a_flapping_network_ends_connected` | rede caindo e voltando 6 vezes: termina conectado, uma sessão por sentido |
| `a_network_drop_while_driving_gives_the_cursor_back` | a rede cai com o mouse no outro PC: o cursor volta para este PC em vez de ficar capturado e escondido |
| `a_pc_that_stops_answering_right_after_approval_still_connects` | o PC aprovado não responde por 3,2 s logo após a aprovação (o Windows recém-instalado): conecta sem segundo Conectar |
| `a_reinstalled_pc_gets_no_input_until_paired_again` | o outro PC reinstalado (identidade nova, mesmo endereço) não recebe nada até ser aprovado; ao adicioná-lo de novo, este PC é avisado de que a identidade mudou, aprova, e o link segue |
| `a_revoked_pc_stays_out_until_allowed_again` | um PC revogado não entra nem com Conectar, e não gera pedido; depois de permitido de novo, conecta |
| `both_pcs_pressing_connect_at_once_end_with_one_link` | os dois apertam Conectar ao mesmo tempo: um link que fica estável |

**Achado e corrigido:** com a rede caindo (ou o outro PC reiniciando)
enquanto o mouse estava nele, este PC continuava capturado com o cursor
escondido, sem cursor em nenhuma tela, até o atalho de liberar. O envio por
UDP num link morto não dá erro; agora, quando a camada de conexão fecha o
link do PC controlado, o serviço devolve o mouse (`release_if_driving_a_lost_link`).

## Ele pega bug? (verificação por mutação)

Para cada grupo de cenários, quebrei o código de produção de propósito, rodei o
simulador e restaurei o código:

| Mutação | Resultado |
|---|---|
| `src/capture.rs`: trocar `release_at(pos, along)` por `release()` (o bug R-25: cursor volta sem a coordenada) | **pegou**: 2 cenários básicos falham |
| `src/capture.rs`: desligar o guard de backswing da origem | **pegou**: os 3 cenários com origem GNOME falham. Os cenários básicos, sem manias, **não** pegam: sem backswing, o guard não é exercitado |
| `input-clipboard`: `Limits::accepts` sempre `true` (o emissor não checa tamanho) | **pegou**: `the_sender_does_not_offer_an_image_over_its_limit` |
| `input-clipboard/src/transfer.rs`: desligar a checagem de tamanho do receptor | **pegou**: `the_receiver_refuses_an_image_over_its_limit` |
| `src/emulation.rs`: reportar o `EdgeReturn` pela borda oposta | **não pegou, e é o esperado**: B só guarda a sessão que está dirigindo agora, e `service_core::return_targets` devolve para ela quando só existe uma |
| `src/client.rs`: `set_config` sem recalcular `state.ips` (o bug do Connect da aba Network) | **pegou**: `a_device_added_from_the_network_page_without_a_name_connects`. Com um nome que não resolve **não** pega: a falha da resolução grava a lista DNS vazia e, de tabela, recalcula os endereços. Por isso existem os dois cenários |
| `src/lock_sync.rs`: desligar a proteção contra eco | **não pegou no simulador, e é o esperado**: o eco chega a um PC que já está no mesmo estado e não faz nada. A proteção só importa quando os dois mudam ao mesmo tempo; o teste unitário `the_echo_of_an_applied_change_is_not_broadcast` pega |
| `screen.rs`: a soltura de uma tecla pressionada antes da captura é engolida (o bug R-42) | **pegou**: 4 cenários de `input_scenarios.rs` e 3 passeios de `random_walk.rs` falham |
| `release_keys` deixa de soltar as teclas, ou os botões | **pegou**: cenários de `input_scenarios.rs` falham nos 4 pares |
| Sem as repetições de soltura (`release_repeat.rs`) | **pegou**: `releases_lost_in_a_burst_still_arrive` falha nos 4 pares |
| `screen.rs`: o PC que captura engole a trava injetada (o bug R-28) | **pegou**: 4 cenários de `lock_scenarios.rs` falham |
| `src/capture.rs`: `REMOTE_ENTRY_DWELL` = 0 (o receptor não ignora o jitter logo depois da entrada) | **não pegou, e é informação útil**: o guard da origem descarta o movimento para trás perto da borda, então o cursor de B nunca volta a menos de 2 px da borda dentro dos 300 ms. Com a build atual nos dois lados, a janela do receptor é proteção redundante; ela importa com uma origem antiga sem o guard (0.2.18), que o simulador não roda |

## Achado e corrigido: R-27

Com `Personality::gnome()` no receptor, o simulador mostrou que o cursor podia
voltar para a origem **sem a coordenada de retorno**:

1. B (GNOME) está sendo dirigido por A há mais de 300 ms (`REMOTE_ENTRY_DWELL`);
2. o usuário leva o cursor até a borda de entrada de B;
3. o portal de captura reporta `BeginAt(along)` na barreira `EnterOnly`;
4. a `CaptureTask` repassava isso como take-back em
   `ICaptureEvent::CaptureBegin(handle)`, que **não carregava a coordenada**, e
   `src/service.rs` chamava `request_handoff(addr, None)`;
5. esse pedido chegava antes do `EdgeReturn` da emulação (que tem a
   coordenada), e A recolocava o cursor no ponto de entrada antigo.

**Correção:** `ICaptureEvent::CaptureBegin(handle, along)` leva o `along` do
`BeginAt` (ou `None` para um `Begin` sem coordenada), e o service o repassa ao
`request_handoff`, que já descarta a coordenada para peers sem a capability
`RETURN_COORDINATE`. Não muda nada na wire: o `LeaveAt` já existia.

**Verificação:** `a_gnome_receiver_returns_with_the_coordinate` falhava em 5 de
5 execuções antes da correção e passa em 5 de 5 depois. Com a correção
desfeita só em `src/service.rs`, ele volta a falhar. O teste unitário
`src/capture.rs::a_take_back_without_a_crossing_coordinate_carries_none` cobre
o caso sem coordenada.

**Ainda vale conferir na mão:** o achado depende do modelo de jitter do GNOME
(`Begin` a até 2 px da barreira). O comentário em `input-emulation/src/lib.rs`
diz que o portal "não reporta barreiras de forma confiável" para movimento
injetado, então às vezes ele reporta. Num Ubuntu real recebendo o cursor, fique
um pouco na tela do Ubuntu, volte devagar até a borda e confira que o cursor
reaparece na origem na mesma altura (`LAN_MOUSE_HANDOFF_TRACE=1` registra o
caminho).

## Popups do portal "Área de trabalho remota"

**Sintoma:** durante sessões de desenvolvimento, janelas "Área de trabalho
remota" (com "Permitir acesso à área de transferência") apareciam e sumiam
sozinhas na tela.

**Causa:** todo `Service` cria um `ClipboardTask`, que chama
`input_clipboard::default_backend()`. No Wayland, isso abre o
`PortalClipboard`, uma sessão RemoteDesktop só de clipboard, e o GNOME mostra o
diálogo. Quem subia serviços durante o desenvolvimento:

- o simulador (um diálogo por PC simulado: o cenário de 3 PCs abria 3);
- os scripts `scripts/qa-two-instances.sh` e `scripts/qa-handoff-shutdown.sh`,
  que sobem daemons com captura e emulação `dummy`, mas com o clipboard real.

**Correção:** o simulador injeta um clipboard em memória
(`ServiceOptions::clipboard_backend`), e os scripts sobem o daemon com
`--no-clipboard`, que já existia: com o clipboard desligado, o `ClipboardTask`
espera e nunca cria o backend.

**Verificação:** `dbus-monitor` na sessão, filtrando chamadas para
`org.freedesktop.portal.Desktop`, com uma leitura de propriedade como controle
positivo (o monitor viu essa leitura):

- `cargo test --workspace` (930 testes): **0** chamadas `CreateSession`,
  `SelectDevices`, `Start` ou `RequestClipboard`;
- `scripts/qa-two-instances.sh dual`: **0** chamadas, cenário passou.

Para conferir de novo:

```sh
dbus-monitor --session "type='method_call',destination='org.freedesktop.portal.Desktop'" &
cargo test --workspace
# nenhuma linha com member=CreateSession deve aparecer
```

## Limitações

- **Relógio real.** O DTLS precisa dele, e o `Service` usa `std::time::Instant`.
  Por isso cada cenário leva de 0,2 s a 1 s, e as esperas são prazos. Um relógio
  virtual exige transporte em memória e tempo injetado (ver
  [handoff-state-machine.md](../design/handoff-state-machine.md), §3.1).
- **Manias são modelos.** As personalidades reproduzem o que os traces
  mostraram, não o SO inteiro. Faltam, por exemplo: DPI misto, várias telas por
  PC, a emulação do Windows reportando overshoot em qualquer borda (R-01) e o
  receptor antigo 0.2.18.
- **A mão do PC dirigido não é simulada.** Mover o mouse físico de B enquanto
  A dirige B (o take-back deliberado) ainda não existe.
- **Clipboard em memória.** A conversão de formato de cada SO (PNG ↔ DIB no
  Windows, MIME do portal) não passa pelo simulador; ela tem testes próprios em
  `input-clipboard`. O simulador cobre o sync, a transferência e os limites.
- **Teclado e botões** chegam na emulação (`ScreenState::injected_other`), mas
  nenhum cenário verifica isso ainda.
- **Portas.** A porta livre é reservada e liberada antes de o listener fazer
  bind, então existe uma janela pequena de corrida. O listener faz bind em
  `0.0.0.0` durante o teste. Só `127.0.0.1` é confiável, então nenhum outro
  host da rede conecta sem aprovação.
- **Só Unix.** O socket IPC por caminho (`AsyncFrontendListener::new_at`) não
  existe no Windows.

## Próximos passos sugeridos

1. **Replay de trace:** transformar um JSONL de
   [handoff-trace.md](handoff-trace.md) gravado num bug real em roteiro de
   `move_mouse`, para que o bug achado na mão vire teste permanente.
2. **Take-back e peer caindo:** a mão em B durante o controle remoto, e
   derrubar o serviço de um PC no meio do handoff ou de uma transferência de
   clipboard (R-15, R-23).
3. **Teclado:** teclas e modificadores presos quando o handoff acontece com
   uma tecla segurada.
4. **Relógio virtual**, depois da migração para as máquinas de estado puras.
