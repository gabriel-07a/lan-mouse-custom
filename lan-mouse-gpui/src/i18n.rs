//! Tiny, dependency-free UI language support (English / Brazilian Portuguese).
//!
//! The frontend stores the choice in its own file instead of the service
//! config: the language is a presentation concern and must not cause the
//! service to rewrite `config.toml` or emit IPC events.

use std::path::PathBuf;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Language {
    #[default]
    English,
    PortugueseBrazil,
}

impl Language {
    pub(crate) fn load() -> Self {
        // `LAN_MOUSE_GPUI_LANGUAGE=pt-br|en` wins over the saved choice (UI
        // screenshots, demo mode).
        let text = match std::env::var("LAN_MOUSE_GPUI_LANGUAGE") {
            Ok(text) => text,
            Err(_) => {
                let Some(path) = Self::path() else {
                    return Self::English;
                };
                let Ok(text) = std::fs::read_to_string(path) else {
                    return Self::English;
                };
                text
            }
        };
        match text.trim().to_ascii_lowercase().as_str() {
            "pt-br" | "pt_br" | "portuguese" => Self::PortugueseBrazil,
            _ => Self::English,
        }
    }

    pub(crate) fn save(self) {
        let Some(path) = Self::path() else {
            return;
        };
        if let Some(parent) = path.parent()
            && let Err(error) = std::fs::create_dir_all(parent)
        {
            log::warn!("could not create the language config directory: {error}");
            return;
        }
        let text = match self {
            Self::English => "en",
            Self::PortugueseBrazil => "pt-BR",
        };
        if let Err(error) = std::fs::write(&path, text) {
            log::warn!("could not save the UI language: {error}");
        }
    }

    fn path() -> Option<PathBuf> {
        #[cfg(windows)]
        let base = std::env::var_os("APPDATA").map(PathBuf::from);
        #[cfg(not(windows))]
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")));
        base.map(|base| base.join("lan-mouse").join("frontend-language"))
    }

    /// Translate a fixed English UI string.
    pub(crate) fn tr(self, english: &'static str) -> &'static str {
        match self {
            Self::English => english,
            Self::PortugueseBrazil => match english {
                "Devices" => "Dispositivos",
                "Network" => "Rede",
                "Settings" => "Configurações",
                "+ Add device" => "+ Adicionar dispositivo",
                "Add device" => "Adicionar dispositivo",
                "Scan network" => "Procurar na rede",
                "Add" => "Adicionar",
                "Connect" => "Conectar",
                "Cancel" => "Cancelar",
                "Disconnect" => "Desconectar",
                "Demo mode" => "Demonstração",
                "fingerprint (optional, advanced)" => "impressão digital (opcional, avançado)",
                "the other PC is on the" => "posição do outro PC:",
                "Approve this PC on the other one and check that it shows this code" => {
                    "Aprove este PC no outro e confira se ele mostra este código"
                }
                "Service running" => "Serviço ativo",
                "Service offline" => "Serviço parado",
                "The other PC does not accept this PC anymore (it may have been reset or removed it). Press Connect to ask it again: it will show a request to approve." => {
                    "O outro PC não aceita mais este PC (pode ter sido reinstalado ou removido). Clique em Conectar para pedir de novo: ele vai mostrar um pedido para aprovar."
                }
                "Service unavailable, retrying" => "Serviço indisponível, tentando de novo",
                "Lost connection to the Lan Mouse service, reconnecting…" => {
                    "Conexão com o serviço do Lan Mouse perdida, reconectando…"
                }
                "Go to this PC" => "Ir para este PC",
                "Edit" => "Editar",
                "Remove" => "Remover",
                "Side" => "Lado",
                "Screens" => "Telas",
                "Keep the Wi-Fi awake" => "Manter o Wi-Fi acordado",
                "direct cable" => "cabo direto",
                "Cable" => "Cabo",
                "Hide tip" => "Ocultar dica",
                "Tip: for the fastest, steadiest cursor, connect the two PCs with a network cable. Just plug it in: Lan Mouse finds the other PC on the cable and switches to it without disconnecting, and back to the network when you unplug it." => {
                    "Dica: para o cursor mais rápido e estável, ligue os dois PCs com um cabo de rede. É só conectar: o Lan Mouse encontra o outro PC pelo cabo e passa para ele sem desconectar, e volta para a rede quando você tira o cabo."
                }
                "While another PC is connected, a tiny constant traffic (about 3 KB/s) keeps both PCs' Wi-Fi radios from dozing, so motion never waits for them to wake up; on Linux the Wi-Fi power save is also turned off. Turn it off to compare, or to save battery." => {
                    "Enquanto outro PC está conectado, um tráfego mínimo constante (uns 3 KB/s) não deixa o Wi-Fi dos dois PCs cochilar, então o movimento nunca espera o rádio acordar; no Linux a economia de energia do Wi-Fi também é desligada. Desligue para comparar ou para poupar bateria."
                }
                "Collect logs from both PCs" => "Coletar logs dos dois PCs",
                "Collecting logs…" => "Coletando logs…",
                "Open reports folder" => "Abrir pasta dos relatórios",
                "left" => "esquerda",
                "right" => "direita",
                "top" => "topo",
                "bottom" => "baixo",
                "Disconnected" => "Desconectado",
                "Connecting…" => "Conectando…",
                "Reconnecting…" => "Reconectando…",
                "Connected" => "Conectado",
                "Peer connected" => "Peer conectado",
                "offline" => "offline",
                "Language" => "Idioma",
                "English" => "English",
                "Português (Brasil)" => "Português (Brasil)",
                "General" => "Geral",
                "Cursor hiding extension active" => "Extensão de esconder o cursor ativa",
                "Cursor hiding extension installed but not enabled" => {
                    "Extensão de esconder o cursor instalada, mas não ativada"
                }
                "Log out and back in once if the cursor is still visible." => {
                    "Saia e entre na sessão uma vez se o cursor ainda estiver visível."
                }
                "Enable it and log out/in once to hide the cursor on this PC." => {
                    "Ative a extensão e saia/entre uma vez para esconder o cursor neste PC."
                }
                "Hide the local cursor on GNOME Wayland" => {
                    "Esconder o cursor local no GNOME Wayland"
                }
                "Installs the optional GNOME Shell extension. Wayland loads it after a logout/login." => {
                    "Instala a extensão opcional do GNOME Shell. O Wayland a carrega após sair e entrar."
                }
                "Reinstall extension" => "Reinstalar extensão",
                "Enable extension" => "Ativar extensão",
                "Install extension" => "Instalar extensão",
                "Local cursor while controlling another PC" => {
                    "Cursor local enquanto controla outro PC"
                }
                "Extension installed. Log out and back in to activate it." => {
                    "Extensão instalada. Saia e entre na sessão para ativá-la."
                }
                "Extension installation failed" => "Falha ao instalar a extensão",
                "Cursor hiding extension needs a logout" => {
                    "A extensão de cursor precisa sair e entrar na sessão"
                }
                "The GNOME Shell extension was installed. Log out and back in once to activate it." => {
                    "A extensão do GNOME Shell foi instalada. Saia e entre na sessão uma vez para ativá-la."
                }
                "OK" => "OK",
                "Input" => "Entrada",
                "Clipboard" => "Área de transferência",
                "Pairing" => "Pareamento",
                "About" => "Sobre",
                "Change port" => "Mudar porta",
                "Save configuration" => "Salvar configuração",
                "Refresh history" => "Atualizar histórico",
                "Quit Lan Mouse" => "Sair do Lan Mouse",
                "Disable" => "Desativar",
                "Enable" => "Ativar",
                "Copy address" => "Copiar endereço",
                "Copy fingerprint" => "Copiar impressão digital",
                "Approve" => "Aprovar",
                "No known devices." => "Nenhum dispositivo conhecido.",
                "No devices yet" => "Nenhum dispositivo ainda",
                "Unknown device" => "Dispositivo desconhecido",
                "RTT history (last samples)" => "Histórico de RTT (últimas amostras)",
                "Connecting to Lan Mouse service…" => "Conectando ao serviço do Lan Mouse…",
                "Connected to service" => "Conectado ao serviço",
                "Not connected to the Lan Mouse service yet" => {
                    "Ainda não conectado ao serviço do Lan Mouse"
                }
                "Scanning the local network…" => "Procurando na rede local…",
                "Add allowed address" => "Adicionar endereço permitido",
                "IPv4 address or CIDR. Tab switches fields, Enter saves, Esc cancels." => {
                    "Endereço IPv4 ou CIDR. Tab troca de campo, Enter salva, Esc cancela."
                }
                "Authorize certificate" => "Autorizar certificado",
                "Fingerprint and display name of the peer. Tab switches fields." => {
                    "Fingerprint e nome de exibição do peer. Tab troca de campo."
                }
                "Edit client" => "Editar cliente",
                "Hostname/IP and port. Leave the hostname empty to use the address." => {
                    "Hostname/IP e porta. Deixe o hostname vazio para usar o endereço."
                }
                "Rename device" => "Renomear dispositivo",
                "Display name only; the certificate fingerprint stays the identity." => {
                    "Apenas o nome de exibição; o fingerprint do certificado continua sendo a identidade."
                }
                "Change listening port" => "Mudar porta de escuta",
                "The UDP listener is recreated on this port. Peers must use the same port." => {
                    "O listener UDP é recriado nesta porta. Os peers precisam usar a mesma porta."
                }
                "Save" => "Salvar",
                "display name" => "nome de exibição",
                "address" => "endereço",
                "unknown" => "desconhecido",
                "unavailable" => "indisponível",
                "unknown backend" => "backend desconhecido",
                "backend unavailable" => "backend indisponível",
                "disabled" => "desativado",
                "enabled" => "ativado",
                "capture enabled" => "captura ativada",
                "capture disabled" => "captura desativada",
                "emulation enabled" => "emulação ativada",
                "emulation disabled" => "emulação desativada",
                "pairing window open" => "janela de pareamento aberta",
                "open a 60 second pairing window" => {
                    "abrir uma janela de pareamento de 60 segundos"
                }
                "No authorized devices." => "Nenhum dispositivo autorizado.",
                "No address rules." => "Nenhuma regra de endereço.",
                "Allowed addresses" => "Endereços permitidos",
                "Authorized devices" => "Dispositivos autorizados",
                "⚠ broad range: this can auto-authorize devices outside your LAN" => {
                    "⚠ faixa ampla: isto pode autorizar automaticamente dispositivos fora da sua LAN"
                }
                "Diagnostics & history" => "Diagnóstico e histórico",
                "Export policy" => "Exportar política",
                "Copy exported" => "Copiar exportado",
                "not exported yet" => "ainda não exportado",
                "connected" => "conectado",
                "unconfirmed" => "não confirmado",
                "Block" => "Bloquear",
                "Rename" => "Renomear",
                "Revoke" => "Revogar",
                "Keep" => "Manter",
                "Pairing review" => "Revisão de pareamento",
                "Devices adopted while the pairing window was open. Keep them or revoke access." => {
                    "Dispositivos adotados enquanto a janela de pareamento estava aberta. Mantenha-os ou revogue o acesso."
                }
                "Lan Mouse — unofficial fork · GPUI frontend · GPL-3.0-or-later" => {
                    "Lan Mouse — fork não oficial · interface GPUI · GPL-3.0-or-later"
                }
                "Reenable" => "Reativar",
                "Open" => "Abrir",
                "Pairing…" => "Pareando…",
                "Trust new certificate" => "Confiar no novo certificado",
                "Host" => "Host",
                "Port" => "Porta",
                "Fingerprint" => "Fingerprint",
                "hostname / IP" => "hostname / IP",
                "Type a hostname or IPv4 address. Tab switches fields, Enter adds, Esc cancels." => {
                    "Digite um hostname ou endereço IPv4. Tab troca de campo, Enter adiciona, Esc cancela."
                }
                "Deny" => "Negar",
                "Cursor speed while controlled remotely" => {
                    "Velocidade do cursor ao ser controlado remotamente"
                }
                "applies when another PC controls this computer; 100% = 1:1" => {
                    "aplica quando outro PC controla este computador; 100% = 1:1"
                }
                "Dragging to the edge" => "Arrastando até a borda",
                "Windows mouse acceleration on the other PC" => {
                    "Aceleração do mouse do Windows no outro PC"
                }
                "On" => "Ligada",
                "Create diagnostic report" => "Gerar diagnóstico",
                "Diagnostic report saved:" => "Diagnóstico salvo:",
                "Off" => "Desligada",
                "When this PC's mouse controls another PC, the cursor there follows Windows' pointer acceleration (\"Enhance pointer precision\"): a fast move goes as far there as it does here. Off: it follows the raw mouse counts and the pointer speed only, so fast moves travel less. Experimental: keep it off with a drawing tablet or over Remote Desktop." => {
                    "Quando o mouse deste PC controla outro PC, o cursor de lá segue a aceleração do Windows (\"Aprimorar precisão do ponteiro\"): um movimento rápido anda lá o mesmo que aqui. Desligada: segue só as contagens do mouse e a velocidade do ponteiro, e movimentos rápidos andam menos. Experimental: deixe desligada se usar mesa digitalizadora ou Área de Trabalho Remota."
                }
                "Hold at the edge" => "Segurar na borda",
                "Cross" => "Atravessar",
                "hold: a drag stays on this PC until the button is let go; cross: the drag ends at the edge and the cursor goes over" => {
                    "segurar: o arraste fica neste PC até soltar o botão; atravessar: o arraste termina na borda e o cursor passa"
                }
                "Find Lan Mouse instances on the local IPv4 network." => {
                    "Encontre instâncias do Lan Mouse na rede IPv4 local."
                }
                "No devices discovered yet. Press Scan network." => {
                    "Nenhum dispositivo descoberto ainda. Clique em Procurar na rede."
                }
                "No Lan Mouse answered. Check that it is running on the other PC \
                 and that its firewall allows UDP 4245." => {
                    "Nenhum Lan Mouse respondeu. Confira se ele está aberto no outro PC \
                     e se o firewall dele libera a porta UDP 4245."
                }
                "Show" => "Mostrar",
                "Hide" => "Ocultar",
                "Configured" => "Configurado",
                "configured" => "configurado",
                "Lan Mouse available" => "Lan Mouse disponível",
                "host reachable (Lan Mouse not confirmed)" => {
                    "host acessível (Lan Mouse não confirmado)"
                }
                "fingerprint verified" => "fingerprint verificado",
                "fingerprint not verified" => "fingerprint não verificado",
                "fingerprint unavailable" => "fingerprint indisponível",
                "this computer" => "este computador",
                "port" => "porta",
                "certificate" => "certificado",
                "Hostname" => "Hostname",
                "Fingerprint (optional, advanced)" => "Fingerprint (opcional, avançado)",
                "peer is on the" => "o peer está no",
                "build mismatch with this peer; update both machines" => {
                    "build diferente do peer; atualize as duas máquinas"
                }
                "last error:" => "último erro:",
                _ => english,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn english_is_identity_and_portuguese_translates_known_labels() {
        assert_eq!(Language::English.tr("Devices"), "Devices");
        assert_eq!(Language::PortugueseBrazil.tr("Devices"), "Dispositivos");
        assert_eq!(Language::PortugueseBrazil.tr("Language"), "Idioma");
    }

    #[test]
    fn unknown_keys_fall_back_to_english() {
        assert_eq!(
            Language::PortugueseBrazil.tr("some new technical label"),
            "some new technical label"
        );
    }
}
