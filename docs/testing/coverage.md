# Cobertura — baseline e ratchet

Medido em 2026-12-15 (commit `aebed63`, job "coverage (Linux)") com
`scripts/coverage.sh`: **83,7%** das linhas. O simulador e os testes em `src/`
entram na conta. O mínimo exigido pelo CI está em `.github/coverage-floor`.

## Módulos (lines)

| Módulo | Cobertura | Observação |
|---|---|---|
| `src/service_core.rs`, `src/coalesce.rs` | 100% | decisões puras, movimento |
| `input-emulation/src/absolute.rs` | 98,8% | tracker/âncora/overshoot |
| `src/devices.rs` | 97,8% | permissões |
| `src/client.rs` | 95,9% | estado/identidade/capabilities |
| `src/listen.rs` | 95,1% | policy gate, sessões |
| `src/connect.rs` | 94,8% | dial, retry, auth, caps |
| `src/capture.rs` | 92,7% | task principal |
| `src/wired/nm_direct.rs` | 91,7% | cabo direto, com um NetworkManager de mentira |
| `src/emulation.rs` | 88,8% | task principal |
| `src/service.rs` | 77,4% | orquestração, pelo simulador de mesa |
| `src/discovery.rs` | 69,1% | falta a descoberta pelo cabo em uma rede real |
| `src/doctor.rs` | 40,0% | diagnóstico do sistema |
| `lan-mouse-cli/src/lib.rs` | 33,7% | comandos CLI |
| `input-clipboard/src/portal.rs` | 53,3% | clipboard no GNOME |
| `input-clipboard/src/{x11,wayland}.rs` | 3% / 16% | rodam no job headless, fora desta conta |
| `input-capture/src/{libei,layer_shell}.rs` | 39% / 7% | idem, em parte ([real-compositors.md](real-compositors.md)) |

## Regras de ratchet

1. O CI usa `scripts/coverage.sh --check <threshold>`.
2. O mínimo fica cerca de 3 pontos abaixo do medido.
3. Quando a cobertura cresce, o mínimo sobe junto; nunca desce para uma
   mudança passar.
4. Metas por área:
   - `service_core` + `coalesce` + `proto`: ≥ 95%;
   - `connect`/`client`/`listen`/`capture`/`emulation`: ≥ 85%;
   - `service`: ≥ 75%;
   - backends de SO/UI: medidas apenas onde o CI nativo executa; código FFI
     exclusivo é documentado como exclusão.
5. Não aceitar queda sem justificativa no PR; exceções entram como exclusão
   documentada (ex.: código `#[cfg(windows)]` não executado no Linux runner).

## Exclusões previstas

- Código que só compila em outro SO (`windows`, `macos`) quando o runner não é
  nativo;
- wrappers FFI triviais sem lógica;
- UI puramente visual (layout/render) que não pode ser testada sem GPU.

## Comandos

```sh
# relatório completo (tabela)
cargo llvm-cov --workspace --all-features --summary-only

# relatório LCOV + threshold
scripts/coverage.sh --check 55
```
