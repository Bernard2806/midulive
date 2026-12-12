//! Ventana «Acerca de CachyCast»: versión, atribución a Midulive, copyright, licencia y enlaces.
//!
//! Cumple los avisos legales que exige la GPL-3.0 (sección 0, «Appropriate Legal Notices»)
//! y los términos adicionales de atribución y marca de `NOTICE.md` (sección 7).

use crate::i18n::tr;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

const FORK_REPO: &str = "https://github.com/Bernard2806/cachycast";
const UPSTREAM_REPO: &str = "https://github.com/midudev/midulive";

pub fn open(window: &mut Window, cx: &mut App) {
    if window.has_active_dialog(cx) {
        return;
    }
    window.open_dialog(cx, |dialog, _, cx| dialog.w(px(480.)).child(body(cx)));
}

fn body(cx: &App) -> Div {
    let theme = cx.theme();
    let link = |id: &'static str, label: &'static str, url: String| {
        Button::new(id).xsmall().ghost().icon(IconName::ExternalLink).label(label).on_click(move |_, _, cx| cx.open_url(&url))
    };
    v_flex()
        .gap_3()
        .items_center()
        .text_center()
        .pb_2()
        .child(
            v_flex()
                .items_center()
                .child(div().text_lg().font_semibold().child("CachyCast"))
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(trf!("Versión {} · Linux (CachyOS)", "Version {} · Linux (CachyOS)", env!("CARGO_PKG_VERSION"))),
                ),
        )
        .child(
            div()
                .text_sm()
                .font_medium()
                .child("Based on Midulive by midudev (https://github.com/midudev/midulive)"),
        )
        .child(div().text_xs().text_color(theme.muted_foreground).child("Copyright © 2026 Miguel Ángel Durán (midudev)"))
        .child(div().text_xs().text_color(theme.muted_foreground).child(tr(
            "Software libre bajo GNU General Public License versión 3, con los términos adicionales de atribución y marca de NOTICE.md. \
             Este proyecto es un fork independiente no oficial ni respaldado por midudev. Se ofrece SIN NINGUNA GARANTÍA.",
            "Free software under the GNU General Public License version 3, with the additional attribution and trademark terms in NOTICE.md. \
             This is an independent unofficial fork not endorsed by midudev. It comes with ABSOLUTELY NO WARRANTY.",
        )))
        .child(
            h_flex()
                .gap_1()
                .flex_wrap()
                .justify_center()
                .child(link("about-source", tr("Código fuente", "Source code"), FORK_REPO.into()))
                .child(link("about-upstream", "Midulive (original)", UPSTREAM_REPO.into()))
                .child(link("about-license", tr("Licencia", "License"), format!("{FORK_REPO}/blob/main/LICENSE")))
                .child(link("about-notice", tr("Términos adicionales", "Additional terms"), format!("{FORK_REPO}/blob/main/NOTICE.md")))
                .child(link(
                    "about-third-party",
                    tr("Licencias de terceros", "Third-party licenses"),
                    format!("{FORK_REPO}/blob/main/THIRD_PARTY_LICENSES.md"),
                )),
        )
}
