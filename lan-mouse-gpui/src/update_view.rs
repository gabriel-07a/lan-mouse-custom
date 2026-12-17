//! The Updates card of Settings and the update check behind it.

use gpui::{Context, div, prelude::*, rgb};

use crate::update::{self, Build, Method, Release};
use crate::{ACCENT, AMBER, BORDER, CARD, Dashboard, GREEN, Language, MUTED, RED, TEXT};

#[derive(Clone, Debug, Default)]
pub(crate) enum UpdateStatus {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available(Release),
    Downloading(Release),
    /// the installer (or the release page) was opened
    Opened(Release),
    Failed(String),
}

impl Dashboard {
    /// Look for a newer release in the background.
    pub(crate) fn check_for_update(&mut self, cx: &mut Context<Self>) {
        if matches!(
            self.update_status,
            UpdateStatus::Checking | UpdateStatus::Downloading(_)
        ) {
            return;
        }
        self.update_status = UpdateStatus::Checking;
        let test_versions = self.update_test_versions;
        let task = cx.background_spawn(async move { update::fetch_releases() });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.update_status = match result {
                    Ok(releases) => {
                        match update::choose(&releases, &Build::current(), test_versions) {
                            Some(release) => {
                                log::info!("update available: {}", release.tag);
                                UpdateStatus::Available(release)
                            }
                            None => UpdateStatus::UpToDate,
                        }
                    }
                    Err(e) => {
                        log::warn!("update check failed: {e}");
                        UpdateStatus::Failed(e)
                    }
                };
                cx.notify();
            });
        })
        .detach();
    }

    /// Download and open the installer of `release` (or its page).
    fn install_update(&mut self, release: Release, cx: &mut Context<Self>) {
        if update::method() == Method::Page {
            self.update_status = match update::open(&release.page) {
                Ok(()) => UpdateStatus::Opened(release),
                Err(e) => UpdateStatus::Failed(e),
            };
            return;
        }
        self.update_status = UpdateStatus::Downloading(release.clone());
        let task = cx.background_spawn({
            let release = release.clone();
            async move { update::install(&release) }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.update_status = match result {
                    Ok(path) => {
                        log::info!("opened the installer {}", path.display());
                        UpdateStatus::Opened(release)
                    }
                    Err(e) => {
                        log::warn!("update failed: {e}");
                        UpdateStatus::Failed(e)
                    }
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn set_test_versions(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.update_test_versions == on {
            return;
        }
        self.update_test_versions = on;
        update::save_test_versions(on);
        self.update_status = UpdateStatus::Idle;
        self.check_for_update(cx);
    }

    /// The release to point at from outside Settings (sidebar).
    pub(crate) fn available_update(&self) -> Option<&Release> {
        match &self.update_status {
            UpdateStatus::Available(release) => Some(release),
            _ => None,
        }
    }

    pub(crate) fn render_updates(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let pt = self.language == Language::PortugueseBrazil;
        let kind = |release: &Release| release_label(release, pt);
        let (colour, line) = match &self.update_status {
            UpdateStatus::Idle => (
                MUTED,
                if pt {
                    "Ainda não procurou."
                } else {
                    "Not checked yet."
                }
                .to_string(),
            ),
            UpdateStatus::Checking => (
                MUTED,
                if pt { "Procurando…" } else { "Checking…" }.to_string(),
            ),
            UpdateStatus::UpToDate => (
                GREEN,
                if pt {
                    "Você está na versão mais nova."
                } else {
                    "You are on the newest version."
                }
                .to_string(),
            ),
            UpdateStatus::Available(release) => (
                ACCENT,
                if pt {
                    format!("Nova versão disponível: {}", kind(release))
                } else {
                    format!("New version available: {}", kind(release))
                },
            ),
            UpdateStatus::Downloading(release) => (
                MUTED,
                if pt {
                    format!("Baixando {} e conferindo o SHA-256…", kind(release))
                } else {
                    format!("Downloading {} and checking its SHA-256…", kind(release))
                },
            ),
            UpdateStatus::Opened(release) => (
                GREEN,
                match (update::method(), pt) {
                    (Method::Installer, true) => format!(
                        "Instalador de {} aberto. Siga o instalador; suas configurações e pareamentos são mantidos.",
                        kind(release)
                    ),
                    (Method::Installer, false) => format!(
                        "The {} installer is open. Follow it; your settings and pairings are kept.",
                        kind(release)
                    ),
                    (Method::Page, true) => format!(
                        "Página de {} aberta no navegador (esta cópia foi instalada à mão).",
                        kind(release)
                    ),
                    (Method::Page, false) => format!(
                        "The {} page is open in the browser (this copy was installed by hand).",
                        kind(release)
                    ),
                },
            ),
            UpdateStatus::Failed(e) => (
                RED,
                if pt {
                    format!("Não deu para atualizar: {e}")
                } else {
                    format!("Could not update: {e}")
                },
            ),
        };
        let available = self.available_update().cloned();
        let notes = available
            .as_ref()
            .map(|release| release.notes.clone())
            .filter(|notes| !notes.is_empty());
        let busy = matches!(
            self.update_status,
            UpdateStatus::Checking | UpdateStatus::Downloading(_)
        );
        let choice = |on: bool| {
            if self.update_test_versions == on {
                (ACCENT, 0x081018)
            } else {
                (0x1d2430, TEXT)
            }
        };
        let (on_bg, on_fg) = choice(true);
        let (off_bg, off_fg) = choice(false);
        let update_label = match (update::method(), pt) {
            (Method::Installer, true) => "Atualizar agora",
            (Method::Installer, false) => "Update now",
            (Method::Page, true) => "Abrir a página da versão",
            (Method::Page, false) => "Open the release page",
        };

        div()
            .flex()
            .flex_col()
            .gap_2()
            .p_4()
            .rounded_lg()
            .bg(rgb(CARD))
            .border_1()
            .border_color(rgb(BORDER))
            .child(
                div()
                    .text_base()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(rgb(TEXT))
                    .child(if pt { "Atualizações" } else { "Updates" }),
            )
            .child(div().text_sm().text_color(rgb(colour)).child(line))
            .when_some(notes, |this, notes| {
                this.child(
                    div()
                        .debug_selector(|| crate::test_name("update-notes"))
                        .id("update-notes")
                        .flex()
                        .flex_col()
                        .gap_1()
                        .p_2()
                        .rounded_md()
                        .border_1()
                        .border_color(rgb(BORDER))
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(MUTED))
                                .child(if pt { "O que muda:" } else { "What changes:" }),
                        )
                        .children(notes_lines(&notes).into_iter().map(|line| {
                            div().text_xs().text_color(rgb(TEXT)).child(line)
                        })),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .when_some(available, |this, release| {
                        this.child(self.action_button(
                            "update-install",
                            update_label,
                            ACCENT,
                            0x081018,
                            cx,
                            move |this, _, _, cx| {
                                this.install_update(release.clone(), cx);
                                cx.notify();
                            },
                        ))
                    })
                    .when(!busy, |this| {
                        this.child(self.action_button(
                            "update-check",
                            if pt { "Procurar agora" } else { "Check now" },
                            0x1d2430,
                            TEXT,
                            cx,
                            |this, _, _, cx| {
                                this.check_for_update(cx);
                                cx.notify();
                            },
                        ))
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(TEXT))
                            .child(if pt { "Receber versões de teste" } else { "Receive test versions" }),
                    )
                    .child(self.action_button(
                        "update-test-on",
                        self.tr("On"),
                        on_bg,
                        on_fg,
                        cx,
                        |this, _, _, cx| {
                            this.set_test_versions(true, cx);
                            cx.notify();
                        },
                    ))
                    .child(self.action_button(
                        "update-test-off",
                        self.tr("Off"),
                        off_bg,
                        off_fg,
                        cx,
                        |this, _, _, cx| {
                            this.set_test_versions(false, cx);
                            cx.notify();
                        },
                    )),
            )
            .child(div().text_xs().text_color(rgb(MUTED)).child(if pt {
                "Procura no GitHub ao abrir e a cada 6 horas (o GitHub vê o seu IP, como em qualquer acesso). Só versões oficiais aparecem; com versões de teste ligado, as de teste também. O instalador só é aberto se o SHA-256 bater com o publicado na versão."
            } else {
                "Checks GitHub on start and every 6 hours (GitHub sees your IP, as with any visit). Only official versions are offered; with test versions on, test builds too. The installer is opened only when its SHA-256 matches the one published with the release."
            }))
            .when(self.update_test_versions, |this| {
                this.child(div().text_xs().text_color(rgb(AMBER)).child(if pt {
                    "Versões de teste podem ter problemas. Deixe ligado só nos PCs de teste."
                } else {
                    "Test versions can be broken. Keep this on only on test PCs."
                }))
            })
    }
}

/// How a release is named: `0.3.0`, or `versão de teste 0.3.0 beta 2`.
pub(crate) fn release_label(release: &Release, pt: bool) -> String {
    let name = release
        .version
        .map(|version| version.label())
        .unwrap_or_else(|| release.tag.trim_start_matches('v').to_string());
    match (release.version.is_some_and(|v| v.beta.is_some()), pt) {
        (true, true) => format!("versão de teste {name}"),
        (true, false) => format!("test version {name}"),
        (false, _) => name,
    }
}

/// The summary as plain lines: Markdown headings and emphasis dropped,
/// list items shown with a bullet.
fn notes_lines(notes: &str) -> Vec<String> {
    notes
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            let line = line.trim_start_matches('#').trim().replace("**", "");
            match line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
                Some(item) => format!("• {item}"),
                None => line,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_are_shown_as_plain_lines() {
        assert_eq!(
            notes_lines("## Destaques\n\n- **Sair** fecha tudo.\n* Outra.\nTexto."),
            ["Destaques", "• Sair fecha tudo.", "• Outra.", "Texto."]
        );
    }

    #[test]
    fn betas_are_named_as_test_versions() {
        let release = |tag: &str| Release {
            tag: tag.into(),
            version: crate::update::Version::parse(tag),
            notes: String::new(),
            prerelease: tag.contains('-'),
            published: 0,
            page: String::new(),
            assets: Vec::new(),
        };
        assert_eq!(
            release_label(&release("v0.3.0-beta.2"), true),
            "versão de teste 0.3.0 beta 2"
        );
        assert_eq!(release_label(&release("v0.3.0"), false), "0.3.0");
    }
}
