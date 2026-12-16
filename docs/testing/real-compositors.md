# Testes contra compositores reais

O simulador de mesa (`desk-simulator.md`) finge o sistema operacional; estes
testes rodam os backends de verdade contra um compositor de verdade, sem tocar
na sessão do usuário (D-Bus, runtime dir, dconf e config próprios; headless,
sem dispositivos de entrada reais). Sem o script, cada teste retorna na hora,
então `cargo test` continua hermético.

| Script | Compositor | Testa | CI |
|---|---|---|---|
| `scripts/gnome-headless.sh --test` | GNOME Shell headless, modo Ubuntu (dock com auto-hide) | backend libei com um socket EIS pedido direto ao Mutter (`org.gnome.Mutter.RemoteDesktop`, sem diálogo do portal): controle remoto empurrando o ponteiro contra a borda inferior tem que abrir o dock; modificadores não ficam presos quando o peer some nem ao cruzar a barreira de captura com um deles pressionado; clipboard do portal (abaixo) | semanal (`test-quality.yml`, não bloqueante até ter base verde no GNOME do runner) |
| `scripts/sway-headless.sh --test` | sway headless (wlroots) | emulação wlroots (ponteiro virtual) leva o cursor até a borda; a captura layer-shell tem que começar e repassar o movimento, as teclas e os cliques em ordem; digitar em um PC sem teclado próprio; clipboard `wlr-data-control` com `wl-copy`/`wl-paste` | todo push (`rust.yml`) |
| `scripts/x11-headless.sh --test` | Xvfb (servidor X11) | clipboard X11 com o `xclip` como o outro aplicativo; teclas e botões que o servidor considera pressionados, e tudo solto quando o peer some | todo push (`rust.yml`) |
| `tests/windows_input.rs` | desktop do runner Windows | `SendInput`, hooks de captura, visibilidade do cursor; modificadores, AltGr, botões e roda antes, durante e depois de uma captura, e nada preso ao fechar ou quando o peer some | todo push |
| `input-clipboard/tests/windows_clipboard.rs` | desktop do runner Windows | clipboard do Windows com o PowerShell (.NET) como o outro aplicativo: texto, HTML, imagem, arquivos, senha marcada, cópia grande, clipboard preso por outro programa. Só roda com `LAN_MOUSE_TEST_CLIPBOARD=1`, porque troca o que está copiado | todo push |

## GNOME

- Extensão de teste: `tests/gnome-headless/lan-mouse-test-probe@lan-mouse-custom`
  grava a cada 20 ms posição do ponteiro, geometria do monitor primário e o
  estado do dock em `$LAN_MOUSE_TEST_PROBE`. Ela só é instalada na sessão
  descartável do script.
- Layouts (`GNOME_HEADLESS_SIZE` + `GNOME_HEADLESS_MONITORS`):

  ```sh
  scripts/gnome-headless.sh --test
  GNOME_HEADLESS_SIZE=2560x1600 \
    GNOME_HEADLESS_MONITORS=tests/gnome-headless/laptop-fractional.xml \
    scripts/gnome-headless.sh --test
  GNOME_HEADLESS_SIZE="2560x1600 2560x1440" \
    GNOME_HEADLESS_MONITORS=tests/gnome-headless/laptop-and-monitor.xml \
    scripts/gnome-headless.sh --test
  ```

- Sensibilidade conferida: sem o reenvio de pressão (`inject_pressure`) o teste
  falha (220 empurrões no último pixel, dock fechado); o layout de dois
  monitores falhava antes da correção de borda por monitor.
- `scripts/gnome-headless.sh <comando>` roda qualquer comando dentro da sessão
  (ex.: `gdbus call ... DisplayConfig.GetCurrentState`).

## sway

Precisa do `sway` no PATH, ou de um pacote descompactado:

```sh
apt-get download sway libwlroots-0.19 libseat1 libliftoff0 ...
for d in *.deb; do dpkg-deb -x "$d" root; done
SWAY=$PWD/root/usr/bin/sway SWAY_LD_LIBRARY_PATH=$PWD/root/usr/lib/x86_64-linux-gnu \
  scripts/sway-headless.sh --test
```

O primeiro teste achou um defeito real: a captura layer-shell criada logo após
o construtor ainda não conhecia os monitores e falhava com "no capture window
available"; o construtor agora espera a geometria dos outputs.

Com `--test` o script também roda os testes do clipboard (abaixo); eles
precisam do `wl-clipboard`.

## Clipboard (`input-clipboard/tests/headless.rs`)

Os mesmos cenários rodam no sway e no X11, com aplicativos de verdade copiando
e colando: cada formato nos dois sentidos, textos de 200 KiB a 5 MiB, cópia
acima do limite, vários aplicativos colando ao mesmo tempo, o que já estava
copiado antes de o serviço abrir, senha marcada por gerenciador, arquivos
(só Wayland) e o próprio texto escrito não voltar como cópia nova.

```sh
scripts/x11-headless.sh --test      # precisa de xvfb e xclip
XVFB=$PWD/root/usr/bin/Xvfb XCLIP_DIR=$PWD/root/usr/bin \
  scripts/x11-headless.sh --test    # a partir de pacotes descompactados
```

Na primeira execução eles mostraram que o clipboard X11 nunca tinha
funcionado (R-34).

## Screenshots da interface

`scripts/gui-screenshots.sh <pasta>` abre a interface GPUI em modo de
demonstração (`LAN_MOUSE_GPUI_DEMO=1`: dispositivos fixos cobrindo todos os
estados, nomes longos, código de pareamento, pedido pendente, scan) dentro do
GNOME headless e tira um PNG por página e tamanho de tela, sem tocar no
desktop. Use para revisar layout (elementos cortados, sobrepostos, sem
tradução) antes e depois de mexer na interface.

```sh
(cd lan-mouse-gpui && RUSTFLAGS="-L native=$PWD/../.tools/xkblib" cargo build)
scripts/gui-screenshots.sh /tmp/ui
GUI_LANGUAGE=pt-br GUI_SIZES="1024x2400" GUI_PAGES="devices settings" \
  scripts/gui-screenshots.sh /tmp/ui-pt     # tela alta: a página inteira
```

Variáveis: `GUI_SIZES` (padrão `1920x1080 1366x768 1024x700`), `GUI_PAGES`
(`devices network settings add`; `add` abre o diálogo de adicionar),
`GUI_LANGUAGE` (`en` / `pt-br`). A extensão de teste fotografa a tela quando
`$LAN_MOUSE_TEST_PROBE.shot` aparece com o caminho do PNG.

No GNOME (`input-clipboard/tests/gnome_headless.rs`) o backend do portal fala
com um `org.freedesktop.portal.Desktop` de mentira, que repassa tudo ao
clipboard do Mutter; uma segunda sessão do Mutter é o outro aplicativo. Assim
não há diálogo de permissão, e quem guarda e entrega as cópias é o GNOME.

## O programa instalado e a rede

| Teste | O que é real | Como roda |
|---|---|---|
| `tests/real_program.rs` | o processo `lan-mouse daemon`, todos os comandos `lan-mouse cli` e o `doctor`, e os avisos de suspender e desligar por um `logind` de mentira em um D-Bus próprio | `cargo test --test real_program` |
| `tests/real_network.rs` | dois PCs em redes próprias (network namespaces): a busca na rede inteira, e o cabo direto assumindo e devolvendo a conexão | `sudo scripts/netns.sh --test`, todo push (`rust.yml`) |

Cada PC (`tests/real_pc/mod.rs`) tem pastas próprias, entrada `dummy`, sem
tela, sem D-Bus de sessão e sem `nmcli`: nada alcança a sessão nem a rede de
quem roda.
