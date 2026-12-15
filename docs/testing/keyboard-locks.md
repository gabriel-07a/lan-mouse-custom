# Testes do Caps Lock / Num Lock

Caps Lock e Num Lock são um estado só entre os PCs conectados. Como funciona:
seção "Keyboard locks" do [DOC.md](../../DOC.md). Esta página diz o que cada
camada de teste cobre e o que ainda só se confirma na mão.

## Rodar

```sh
cargo test --lib lock_sync        # decisão: quando avisar, quando alternar
cargo test --lib lock_scenarios   # serviços reais em PCs simulados (~13 s)
```

Os testes marcados "Windows" abaixo só rodam lá (CI: `windows-2022` e
`windows-2025`). Eles alternam o Caps Lock do próprio PC e o restauram.

## O que é automático

| O que pode quebrar | Teste |
|---|---|
| Decisão: primeira leitura, eco, janela de 2 s, trava desconhecida ou desligada | `src/lock_sync.rs` (L0) |
| Leitura do estado no Linux (LEDs em `/sys/class/leds`) | `lock_sync.rs::linux_leds_are_read_from_sysfs` (L0) |
| Leitura do estado no Windows (`GetKeyState`) | `lock_sync.rs::windows_reader_sees_a_caps_lock_toggle` (Windows) |
| Sincronização entre dois serviços, mouse indo e voltando | `src/desk_sim/lock_scenarios.rs` (L3); lista em [desk-simulator.md](desk-simulator.md#caps-lock--num-lock-lock_scenariosrs) |
| O hook do Windows deixa passar só a trava que nós injetamos | `event_thread.rs::only_our_own_injected_lock_keys_pass_the_hook` (Windows, L0) |
| O mesmo com o hook e o teclado de verdade: a trava muda no PC e não volta ao peer | `tests/windows_input.rs::an_injected_caps_lock_toggles_this_pc_while_it_drives_a_peer` (Windows) |

Esse último teste começa a captura com `capture.begin`, como o atalho "ir para",
porque a área de trabalho do CI não entrega o cruzamento da borda. Ele também
injeta uma tecla comum e exige que ela seja capturada: sem isso, um hook parado
passaria por correção.

O simulador não roda o hook do Windows nem o GNOME. Ele imita a diferença que
importa: com `locks_follow_captured_keys`, o PC que controla também alterna a
própria trava, como o GNOME faz com uma tecla capturada. No Windows isso não
acontece, porque o hook pega a tecla antes.

## Roteiro manual

Fazer ao mexer em `lock_sync.rs`, no hook de teclado ou na injeção de teclas.
Os dois PCs com o mesmo commit, Caps Lock desligado no começo.

| # | Passo | Esperado nos dois PCs |
|---|---|---|
| 1 | Com o mouse no PC de origem, ligar o Caps | ligado |
| 2 | Levar o mouse ao outro PC | continua ligado |
| 3 | Com o mouse lá, desligar e ligar o Caps de novo | acompanha cada toque; termina ligado |
| 4 | Voltar o mouse para a origem | continua ligado |
| 5 | Entrar de novo no outro PC | continua ligado (R-28 desligava aqui) |
| 6 | Dois toques rápidos no Caps | termina como começou |
| 7 | Repetir 1 a 6 com Num Lock | igual |

| Quem controla → quem recebe | Situação |
|---|---|
| Windows → Ubuntu (GNOME) | Caps Lock confirmado pelo usuário em 2026-12-15 (`d15d042`); Num Lock pendente |
| Ubuntu (GNOME) → Windows | pendente (R-29) |

## Se falhar

No log do serviço (`service.log` ou `journalctl --user -u lan-mouse-custom`):

- `keyboard locks changed locally (caps=…, num=…)`: este PC viu a trava mudar e
  avisou os outros;
- `syncing keyboard locks from …: injecting keys [58]`: este PC seguiu o outro
  (58 = Caps, 69 = Num).

Um `injecting keys` colado num `entered this device`, sem ninguém ter tocado na
trava, é o sinal do R-28: o PC que controla ficou com o estado antigo.
