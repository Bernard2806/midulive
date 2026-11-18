//! Lienzo vertical, transiciones, efectos, fuente de navegador y comprobaciones previas.

use super::{frame, open, open_shell, test_config};
use crate::config::{BrowserSource, Canvas, Mask, Platform, SourceKind, TransitionKind};
use crate::engine::FrameHealth;
use crate::ui::main_view::{format_count, preflight_problems};
use crate::ui::{dialogs, settings};
use gpui_kit::{AppContext as _, TestAppContext};
use gpui_kit::component::WindowExt as _;

#[gpui_kit::test]
fn vertical_canvas_has_its_own_positions(cx: &mut TestAppContext) {
    let (handle, main) = open(cx);
    cx.update_window(handle, |_, _, cx| {
        main.update(cx, |m, cx| {
            let id = m.add_source("Color".into(), SourceKind::Color { rgb: 0x112233 }, cx);
            let main_rect = m.source(id).unwrap().rect();
            // Al activar el vertical, la fuente recibe una posición encajada en él.
            m.config.vertical.enabled = true;
            m.vertical_changed(cx);
            m.set_editing(Canvas::Vertical, cx);
            assert_eq!(m.canvas(), (1080, 1920));
            let vertical = m.source(id).unwrap();
            assert_eq!(vertical.rect(), (0., 656., 1080., 608.), "1920×1080 encajado en 1080×1920");

            // Mover y ocultar en el vertical no toca el principal.
            m.test_drag((500., 900.), (500., 1000.), true, cx);
            m.edit_source(id, |s| s.visible = false);
            m.scene_changed(cx);
            assert_eq!(m.source(id).unwrap().rect(), (0., 756., 1080., 608.));
            assert!(!m.source(id).unwrap().visible);
            m.set_editing(Canvas::Main, cx);
            assert_eq!(m.source(id).unwrap().rect(), main_rect);
            assert!(m.source(id).unwrap().visible);

            // Deshacer: primero la visibilidad y luego el arrastre en el vertical.
            m.set_editing(Canvas::Vertical, cx);
            m.undo(cx);
            assert!(m.source(id).unwrap().visible);
            assert_eq!(m.source(id).unwrap().rect(), (0., 756., 1080., 608.));
            m.undo(cx);
            assert_eq!(m.source(id).unwrap().rect(), (0., 656., 1080., 608.));
            assert_eq!(m.selected, Some(id));

            // Desactivado el vertical, se vuelve a editar el principal.
            m.config.vertical.enabled = false;
            m.vertical_changed(cx);
            assert_eq!(m.editing_canvas(), Canvas::Main);
            assert_eq!(m.canvas(), (1920, 1080));
        });
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
    main.update(cx, |m, _| m.engine.shutdown());
}

#[gpui_kit::test]
fn renders_with_vertical_canvas_and_new_settings(cx: &mut TestAppContext) {
    let mut config = test_config();
    config.vertical.enabled = true;
    config.normalize();
    let (handle, shell) = open_shell(cx, config);
    let main = shell.read_with(cx, |shell, _| shell.main().clone());
    cx.update_window(handle, |_, _, cx| main.update(cx, |m, cx| m.set_editing(Canvas::Vertical, cx))).unwrap();
    for tab in [0, 1, 2] {
        cx.update_window(handle, |_, window, cx| main.update(cx, |m, cx| settings::open_tab(m, tab, window, cx)))
            .unwrap();
        cx.update_window(handle, |_, window, cx| {
            frame(window, cx);
            assert!(window.has_active_dialog(cx), "ajustes, pestaña {tab}");
            window.close_dialog(cx);
        })
        .unwrap();
    }
    cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
    main.update(cx, |m, _| m.engine.shutdown());
}

#[gpui_kit::test]
fn browser_and_effects_editors_render(cx: &mut TestAppContext) {
    let (handle, main) = open(cx);
    for kind in [
        SourceKind::Browser(BrowserSource { url: "about:blank".into(), ..BrowserSource::default() }),
        SourceKind::Camera { device_id: "no-existe".into() },
    ] {
        cx.update_window(handle, |_, window, cx| {
            main.update(cx, |m, cx| {
                let id = m.add_source("Fuente".into(), kind.clone(), cx);
                if let Some(source) = m.source_mut(id) {
                    source.effects.mask = Mask::Rounded;
                    source.effects.remove_background = true;
                    source.effects.shadow = true;
                }
                dialogs::edit_source(m, id, window, cx);
            });
        })
        .unwrap();
        cx.update_window(handle, |_, window, cx| {
            frame(window, cx);
            assert!(window.has_active_dialog(cx), "el editor debe abrirse: {kind:?}");
            window.close_dialog(cx);
        })
        .unwrap();
    }
    main.update(cx, |m, _| m.engine.shutdown());
}

#[gpui_kit::test]
fn transitions_follow_the_settings(cx: &mut TestAppContext) {
    let (handle, main) = open(cx);
    cx.update_window(handle, |_, _, cx| {
        main.update(cx, |m, cx| {
            m.add_scene(cx);
            assert!(m.engine.in_transition(), "por defecto, fundido al cambiar de escena");
            m.set_transition(Some(TransitionKind::Cut), None, cx);
            let first = m.config.scenes[0].id;
            m.config.active_scene = first;
            m.scene_changed(cx);
            assert!(!m.engine.in_transition(), "el corte es instantáneo");
            assert_eq!(m.config.transition.kind, TransitionKind::Cut);
        });
    })
    .unwrap();
    main.update(cx, |m, _| m.engine.shutdown());
}

#[test]
fn preflight_lists_what_to_fix() {
    let mut config = test_config();
    assert!(preflight_problems(&config, false, &[]).is_empty(), "sin micro ni fuentes, nada que avisar");

    config.audio.mic_enabled = true;
    let problems = preflight_problems(&config, false, &[]);
    assert!(problems[0].contains("no recibe señal"), "{problems:?}");
    config.audio.mic_muted = true;
    assert!(preflight_problems(&config, true, &[])[0].contains("silenciado"));
    config.audio.mic_enabled = false;

    let source = config.new_source("Cámara", SourceKind::Camera { device_id: String::new() });
    let id = source.id;
    config.scenes[0].sources.push(source);
    let problems = preflight_problems(&config, true, &[(id, FrameHealth::Black)]);
    assert_eq!(problems, ["«Cámara» se ve en negro."]);
    assert!(preflight_problems(&config, true, &[(id, FrameHealth::Missing)])[0].contains("no muestra imagen"));
    assert!(preflight_problems(&config, true, &[(id, FrameHealth::Ok)]).is_empty());

    let kick = config.destinations.iter_mut().find(|d| d.platform == Platform::Kick).unwrap();
    kick.enabled = true;
    let problems = preflight_problems(&config, true, &[]);
    assert_eq!(problems, ["Kick: falta la clave de emisión."]);
}

#[test]
fn counts_use_spanish_thousands() {
    assert_eq!(format_count(0), "0");
    assert_eq!(format_count(999), "999");
    assert_eq!(format_count(1234), "1.234");
    assert_eq!(format_count(1234567), "1.234.567");
}

#[gpui_kit::test]
fn youtube_vertical_signal_toggles_with_one_switch(cx: &mut TestAppContext) {
    let (handle, main) = open(cx);
    let id = cx
        .update_window(handle, |_, window, cx| {
            main.update(cx, |m, cx| {
                assert!(!m.config.vertical.enabled);
                let id = m.config.add_vertical_destination(Platform::YouTube).id;
                let enabled = |m: &crate::ui::main_view::MainView| m.config.destinations.iter().find(|d| d.id == id).unwrap().enabled;
                // Sin clave no se activa: se abren los ajustes.
                m.set_destination_enabled(id, true, window, cx);
                assert!(!enabled(m) && window.has_active_dialog(cx));
                window.close_dialog(cx);

                m.config.destinations.iter_mut().find(|d| d.id == id).unwrap().key = "clave-vertical".into();
                m.set_destination_enabled(id, true, window, cx);
                assert!(enabled(m) && m.config.vertical.enabled, "encender la señal enciende el lienzo vertical");
                let dest = m.config.destinations.iter().find(|d| d.id == id).unwrap().clone();
                assert_eq!(m.config.dest_canvas(&dest), Canvas::Vertical);

                // Sin emitir, apagarla no pide confirmación y el lienzo se queda.
                m.set_destination_enabled(id, false, window, cx);
                assert!(!enabled(m) && !window.has_active_dialog(cx) && m.config.vertical.enabled);

                // Apagar el lienzo vertical apaga la señal; el YouTube principal no se toca.
                m.set_destination_enabled(id, true, window, cx);
                let primary = m.config.primary_destination(Platform::YouTube).unwrap().id;
                m.config.destinations.iter_mut().find(|d| d.id == primary).unwrap().enabled = false;
                m.set_vertical_enabled(false, cx);
                assert!(!enabled(m));
                assert_eq!(m.config.primary_destination(Platform::YouTube).unwrap().canvas, Canvas::Main);
                id
            })
        })
        .unwrap();
    // Ajustes y panel de destinos con la señal extra (nombre propio y botón de borrar).
    for tab in [0, 1, 2] {
        cx.update_window(handle, |_, window, cx| main.update(cx, |m, cx| settings::open_tab(m, tab, window, cx)))
            .unwrap();
        cx.update_window(handle, |_, window, cx| {
            frame(window, cx);
            window.close_dialog(cx);
        })
        .unwrap();
    }
    cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
    assert!(main.read_with(cx, |m, _| m.config.destinations.iter().any(|d| d.id == id && d.name == "YouTube vertical")));
    main.update(cx, |m, _| m.engine.shutdown());
}

#[gpui_kit::test]
fn instagram_asks_for_a_fresh_key_each_live(cx: &mut TestAppContext) {
    let mut config = test_config();
    let ig = config.destinations.iter_mut().find(|d| d.platform == Platform::Instagram).unwrap();
    // Servidor local cerrado: la emisión arranca pero no sale nada del Mac.
    ig.server = "rtmp://127.0.0.1:9/rtmp".into();
    ig.key = "IGKEY-viejo-123".into();
    ig.key_used = true;
    ig.enabled = true;
    let id = ig.id;
    let (handle, shell) = open_shell(cx, config);
    let main = shell.read_with(cx, |shell, _| shell.main().clone());
    let toggle = |cx: &mut TestAppContext| {
        cx.update_window(handle, |_, window, cx| main.update(cx, |m, cx| m.toggle_stream(window, cx))).unwrap();
        cx.run_until_parked();
    };
    let ig = |cx: &mut TestAppContext| main.read_with(cx, |m, _| m.config.destinations.iter().find(|d| d.id == id).unwrap().clone());
    cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();

    // Con la clave del directo anterior en el portapapeles no se emite.
    toggle(cx);
    assert!(cx.has_pending_prompt());
    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("IGKEY-viejo-123".into()));
    cx.simulate_prompt_answer("Pegar y emitir");
    cx.run_until_parked();
    assert!(ig(cx).key_spent() && !main.read_with(cx, |m, _| m.engine.is_streaming()));

    // Con la nueva (aunque se copie con la URL delante) se guarda y se emite.
    toggle(cx);
    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("rtmp://127.0.0.1:9/rtmp/IGKEY-nuevo-456\n".into()));
    cx.simulate_prompt_answer("Pegar y emitir");
    cx.run_until_parked();
    assert_eq!((ig(cx).key.as_str(), ig(cx).key_used), ("IGKEY-nuevo-456", false));
    assert!(main.read_with(cx, |m, _| m.engine.is_streaming()));
    cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();

    // Al terminar, la clave queda gastada (y se guarda así).
    toggle(cx);
    assert!(!main.read_with(cx, |m, _| m.engine.is_streaming()));
    assert!(ig(cx).key_spent());
    cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();

    // «Emitir sin Instagram»: se desactiva y se sigue sin él.
    toggle(cx);
    cx.simulate_prompt_answer("Emitir sin Instagram");
    cx.run_until_parked();
    assert!(!ig(cx).enabled && !cx.has_pending_prompt());
    main.update(cx, |m, _| m.engine.shutdown());
}

/// Con el vertical activado se ven los dos lienzos; se puede ocultar
/// cualquiera, pero nunca los dos, y el que se vuelve a mostrar pasa a editarse.
#[gpui_kit::test]
fn preview_shows_one_or_both_canvases(cx: &mut TestAppContext) {
    let (handle, main) = open(cx);
    cx.update_window(handle, |_, _, cx| {
        main.update(cx, |m, cx| {
            assert_eq!(m.shown_canvases(), [Canvas::Main]);
            m.toggle_canvas_shown(Canvas::Main, cx);
            assert_eq!(m.shown_canvases(), [Canvas::Main], "sin vertical no hay nada que alternar");

            m.set_vertical_enabled(true, cx);
            assert_eq!(m.shown_canvases(), Canvas::ALL);
            assert_eq!(m.editing_canvas(), Canvas::Main);

            m.toggle_canvas_shown(Canvas::Main, cx);
            assert_eq!(m.shown_canvases(), [Canvas::Vertical]);
            assert_eq!(m.editing_canvas(), Canvas::Vertical, "se edita el único que se ve");
            assert_eq!(m.config.ui.hidden_canvases, [Canvas::Main], "se recuerda entre sesiones");
            m.set_editing(Canvas::Main, cx);
            assert_eq!(m.editing_canvas(), Canvas::Vertical, "no se edita un lienzo oculto");

            m.toggle_canvas_shown(Canvas::Vertical, cx);
            assert_eq!(m.shown_canvases(), [Canvas::Vertical], "siempre queda uno a la vista");

            m.toggle_canvas_shown(Canvas::Main, cx);
            assert_eq!(m.shown_canvases(), Canvas::ALL);
            assert_eq!(m.editing_canvas(), Canvas::Main, "el que se muestra pasa a editarse");

            m.set_vertical_enabled(false, cx);
            assert_eq!(m.shown_canvases(), [Canvas::Main]);
            assert_eq!(m.editing_canvas(), Canvas::Main);
        })
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
}
