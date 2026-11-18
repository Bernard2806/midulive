//! Pruebas de integración de la UI en ventana headless.

use super::main_view::{BOTTOM, LEFT, MainView, RIGHT, Shell, TOP, drag_crop};
use super::{dialogs, gpu, settings};
use crate::config::{Config, Crop, MIN_VISIBLE, Platform, SourceKind};
use gpui_kit::component::WindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext, WindowOptions};

mod canvases;
mod editing;

/// Fuerza layout, prepaint y paint de un frame completo (detecta pánicos de render).
fn frame(window: &mut gpui_kit::Window, cx: &mut gpui_kit::App) {
    window.refresh();
    let _ = window.draw(cx);
}

fn test_config() -> Config {
    // Perfil aislado: nunca toca la configuración real ni abre dispositivos.
    let dir = std::env::temp_dir().join(format!("midulive-ui-test-{}", std::process::id()));
    unsafe { std::env::set_var("MIDULIVE_CONFIG_DIR", &dir) };
    let mut config = Config::default();
    config.audio.mic_enabled = false;
    config.audio.system_enabled = false;
    config
}

fn open(cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<MainView>) {
    let (handle, shell) = open_shell(cx, test_config());
    let main = shell.read_with(cx, |shell, _| shell.main().clone());
    (handle, main)
}

fn open_shell(cx: &mut TestAppContext, config: Config) -> (AnyWindowHandle, Entity<Shell>) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        cx.set_reduce_motion(true);
    });
    let (handle, shell) = cx
        .update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Shell::new(config, window, cx))
            })
        })
        .expect("open window");
    cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
    (handle, shell)
}

/// El panel inferior y la barra de estado son vistas cacheadas: ni los frames
/// del preview ni los vúmetros (~60 Hz) las reconstruyen, el tick de cada
/// segundo en reposo sólo repinta la barra de estado y un cambio del estado de
/// la app repinta las dos.
#[gpui_kit::test]
fn dock_repaints_only_what_changes(cx: &mut TestAppContext) {
    let (handle, shell) = open_shell(cx, test_config());
    let main = shell.read_with(cx, |shell, _| shell.main().clone());
    // Sin `refresh`: un frame normal reutiliza lo que no está sucio.
    let draw = |cx: &mut TestAppContext| {
        cx.update_window(handle, |_, window, cx| {
            let _ = window.draw(cx);
        })
        .unwrap()
    };
    let renders = |cx: &mut TestAppContext| shell.read_with(cx, |shell, cx| shell.dock_renders(cx));
    draw(cx);
    draw(cx);
    let start = renders(cx);
    assert!(start.0 > 0 && start.1 > 0, "se pintan al abrir: {start:?}");

    let meters = shell.read_with(cx, |shell, _| shell.dock_meters());
    for _ in 0..3 {
        meters.update(cx, |_, cx| cx.notify());
        draw(cx);
        shell.update(cx, |s, cx| s.notify_preview(cx));
        draw(cx);
    }
    assert_eq!(renders(cx), start, "ni los vúmetros ni el preview reconstruyen el panel");

    main.update(cx, |m, cx| m.tick(cx));
    draw(cx);
    assert_eq!(renders(cx), (start.0, start.1 + 1), "en reposo, el tick sólo repinta la barra de estado");

    main.update(cx, |_, cx| cx.notify());
    draw(cx);
    assert_eq!(renders(cx), (start.0 + 1, start.1 + 2), "un cambio de la app repinta las dos");
    main.update(cx, |m, _| m.engine.shutdown());
}

/// El nivel de los vúmetros se pinta encima de sus pistas: el panel anota dónde
/// quedan (micro, sistema y máster; L y R) y siguen ahí aunque el panel se
/// reutilice de la caché.
#[gpui_kit::test]
fn meter_levels_are_painted_over_their_tracks(cx: &mut TestAppContext) {
    let (handle, shell) = open_shell(cx, test_config());
    let main = shell.read_with(cx, |shell, _| shell.main().clone());
    let slots = shell.read_with(cx, |shell, _| shell.meter_slots());
    let tracks: Vec<_> = slots.iter().map(|slot| slot.expect("cada barra anota su posición").0).collect();
    for track in &tracks {
        assert_eq!(f32::from(track.size.height), 4., "{track:?}");
        assert!(f32::from(track.size.width) > 100., "{track:?}");
    }
    // L y R de cada canal, una debajo de otra; los canales, de arriba abajo.
    for pair in tracks.chunks(2) {
        assert_eq!(pair[0].origin.x, pair[1].origin.x);
        assert_eq!(f32::from(pair[1].origin.y - pair[0].origin.y), 7.);
    }
    assert!(tracks[2].origin.y > tracks[1].origin.y && tracks[4].origin.y > tracks[3].origin.y);
    // Con nivel, el panel no se reconstruye y las posiciones no cambian.
    let meters = shell.read_with(cx, |shell, _| shell.dock_meters());
    let before = shell.read_with(cx, |shell, cx| shell.dock_renders(cx));
    meters.update(cx, |m, cx| {
        m.db = [-6., -3., -30., -12., 0., -60.];
        cx.notify();
    });
    cx.update_window(handle, |_, window, cx| {
        let _ = window.draw(cx);
    })
    .unwrap();
    assert_eq!(shell.read_with(cx, |shell, cx| shell.dock_renders(cx)), before);
    assert_eq!(shell.read_with(cx, |shell, _| shell.meter_slots()), slots);
    main.update(cx, |m, _| m.engine.shutdown());
}

#[gpui_kit::test]
fn renders_main_window_and_every_settings_tab(cx: &mut TestAppContext) {
    let (handle, main) = open(cx);
    for tab in 0..5 {
        cx.update_window(handle, |_, window, cx| {
            main.update(cx, |m, cx| settings::open_tab(m, tab, window, cx));
        })
        .unwrap();
        cx.update_window(handle, |_, window, cx| {
            frame(window, cx);
            assert!(window.has_active_dialog(cx), "ajustes, pestaña {tab}");
            window.close_dialog(cx);
        })
        .unwrap();
        cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
    }
}

#[gpui_kit::test]
fn source_editing_flow(cx: &mut TestAppContext) {
    let (handle, main) = open(cx);
    // Añadir texto abre el editor de propiedades.
    cx.update_window(handle, |_, window, cx| {
        main.update(cx, |m, cx| dialogs::add_source(m, dialogs::NewSource::Text, window, cx));
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        frame(window, cx);
        assert!(window.has_active_dialog(cx));
        window.close_dialog(cx);
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        main.update(cx, |m, cx| dialogs::add_source(m, dialogs::NewSource::Color, window, cx));
        window.close_all_dialogs(cx);
        main.update(cx, |m, cx| dialogs::rename_scene(m, window, cx));
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        frame(window, cx);
        assert!(window.has_active_dialog(cx));
        window.close_dialog(cx);
    })
    .unwrap();

    main.update(cx, |m, cx| {
        let sources = &m.config.active_scene().sources;
        assert_eq!(sources.len(), 2);
        assert!(matches!(sources[0].kind, SourceKind::Text { .. }));
        let color_id = sources[1].id;
        assert_eq!(m.selected, Some(color_id), "la fuente nueva queda seleccionada");

        // La fuente de color ocupa todo el lienzo: arrastrarla 100 px la mueve.
        m.test_drag((960., 540.), (1060., 640.), false, cx);
        let s = m.source(color_id).unwrap();
        assert_eq!((s.x, s.y), (100., 100.));

        // Cerca del borde se imanta a 0.
        m.test_drag((960., 540.), (865., 445.), false, cx);
        let s = m.source(color_id).unwrap();
        assert_eq!((s.x, s.y), (0., 0.));

        // Redimensionar desde la esquina inferior derecha mantiene la proporción 16:9.
        m.test_drag((1920., 1080.), (960., 800.), false, cx);
        let s = m.source(color_id).unwrap();
        assert_eq!((s.x, s.y, s.w, s.h), (0., 0., 960., 540.));

        // Bloqueada no se mueve.
        m.source_mut(color_id).unwrap().locked = true;
        m.test_drag((100., 100.), (300., 300.), false, cx);
        assert_eq!(m.source(color_id).unwrap().x, 0.);
        m.source_mut(color_id).unwrap().locked = false;

        m.fit_to_canvas(color_id, cx);
        let s = m.source(color_id).unwrap();
        assert_eq!((s.x, s.y, s.w, s.h), (0., 0., 1920., 1080.));
    });
}

#[gpui_kit::test]
fn stream_requires_a_configured_destination(cx: &mut TestAppContext) {
    let (handle, main) = open(cx);
    cx.update_window(handle, |_, window, cx| {
        main.update(cx, |m, cx| {
            assert!(m.config.destinations.iter().any(|d| d.platform == Platform::Kick));
            m.toggle_stream(window, cx);
            assert!(!m.engine.is_streaming(), "sin destinos no debe emitir");
        });
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        frame(window, cx);
        let _ = window;
    })
    .unwrap();
    main.update(cx, |m, _| m.engine.shutdown());
}

#[gpui_kit::test]
fn side_handles_resize_one_axis_of_color_sources(cx: &mut TestAppContext) {
    let (_handle, main) = open(cx);
    main.update(cx, |m, cx| {
        let id = m.add_source("Color".into(), SourceKind::Color { rgb: 0xFF0000 }, cx);
        // Lateral derecho: sólo cambia el ancho.
        m.test_drag((1920., 540.), (1500., 700.), false, cx);
        assert_eq!(m.source(id).unwrap().rect(), (0., 0., 1500., 1080.));
        // Lateral superior: baja el borde de arriba sin tocar el de abajo.
        m.test_drag((750., 0.), (750., 100.), false, cx);
        assert_eq!(m.source(id).unwrap().rect(), (0., 100., 1500., 980.));
        // Un color sólido no se recorta.
        m.set_crop(id, Crop { left: 10., ..Crop::default() }, cx);
        assert!(m.source(id).unwrap().crop.is_empty());
    });
}

#[core::prelude::v1::test]
fn dragging_crop_handles() {
    let native = (1920., 1080.);
    // Pantalla a media escala en (100, 100): arrastrar el lateral izquierdo 50 px
    // recorta 100 px de la imagen original y deja el resto donde estaba.
    let rect = (100., 100., 960., 540.);
    let (moved, crop) = drag_crop(LEFT, (50., 0.), native, rect, Crop::default());
    assert_eq!(crop, Crop { left: 100., ..Crop::default() });
    assert_eq!(moved, (150., 100., 910., 540.));

    // Esquina inferior derecha con ⌥: recorta los dos lados a la vez.
    let (moved, crop) = drag_crop(RIGHT | BOTTOM, (-80., -40.), native, rect, Crop::default());
    assert_eq!(crop, Crop { right: 160., bottom: 80., ..Crop::default() });
    assert_eq!(moved, (100., 100., 880., 500.));

    // Volver hacia fuera deshace el recorte, pero nunca más allá de la imagen.
    let (moved, crop) = drag_crop(TOP, (0., -500.), native, (100., 150., 960., 490.), Crop { top: 100., ..Crop::default() });
    assert!(crop.is_empty());
    assert_eq!(moved, (100., 100., 960., 540.));

    // El borde arrastrado choca contra el opuesto y siempre queda algo visible.
    let start = Crop { right: 900., ..Crop::default() };
    let (_, crop) = drag_crop(LEFT, (5000., 0.), native, (0., 0., 1020., 1080.), start);
    assert_eq!(crop.left, 1920. - 900. - MIN_VISIBLE);
    assert_eq!(crop.right, 900.);
}

mod countdown {
    use super::{dialogs, frame, open};
    use crate::config::{CountdownState, SourceKind};
    use crate::engine::compositor::countdown_size;
    use gpui_kit::component::WindowExt as _;
    use gpui_kit::{AppContext as _, TestAppContext};

    #[gpui_kit::test]
    fn add_control_and_restyle_a_countdown(cx: &mut TestAppContext) {
        let (handle, main) = open(cx);
        // Añadirla abre el editor; se pinta un frame completo con el diálogo.
        cx.update_window(handle, |_, window, cx| {
            main.update(cx, |m, cx| dialogs::add_source(m, dialogs::NewSource::Countdown, window, cx));
        })
        .unwrap();
        cx.update_window(handle, |_, window, cx| {
            frame(window, cx);
            assert!(window.has_active_dialog(cx));
            window.close_dialog(cx);
        })
        .unwrap();

        let id = main.update(cx, |m, cx| {
            let source = m.config.active_scene().sources.last().unwrap().clone();
            let SourceKind::Countdown(c) = &source.kind else { panic!("no es una cuenta atrás") };
            assert_eq!(c.state, CountdownState::Stopped);
            // La caja mide lo mismo que el texto rasterizado y queda centrada.
            let (w, h) = countdown_size(c).unwrap();
            assert_eq!((source.w, source.h), (w, h));
            assert_eq!(source.x, ((1920. - w) / 2.).round());
            assert_eq!(source.y, ((1080. - h) / 2.).round());

            m.countdown_toggle(source.id, cx);
            let running = |m: &crate::ui::main_view::MainView| match &m.source(source.id).unwrap().kind {
                SourceKind::Countdown(c) => c.state,
                _ => unreachable!(),
            };
            assert!(matches!(running(m), CountdownState::Running { .. }));
            m.countdown_toggle(source.id, cx);
            assert!(matches!(running(m), CountdownState::Paused { .. }));
            m.countdown_reset(source.id, cx);
            assert_eq!(running(m), CountdownState::Stopped);
            m.countdown_toggle(source.id, cx);
            source.id
        });

        // Editor abierto con la cuenta atrás en marcha (rama «En marcha» del render).
        cx.update_window(handle, |_, window, cx| {
            main.update(cx, |m, cx| dialogs::edit_source(m, id, window, cx));
        })
        .unwrap();
        cx.update_window(handle, |_, window, cx| {
            frame(window, cx);
            window.close_dialog(cx);
        })
        .unwrap();

        main.update(cx, |m, cx| {
            m.edit_countdown(id, crate::config::Countdown::reset, cx);
            let before = m.source(id).unwrap().rect();
            // Sólo el color: la caja no cambia.
            assert!(!m.edit_countdown(id, |c| c.style.rgb = 0xFF0000, cx));
            assert_eq!(m.source(id).unwrap().rect(), before);
            // Letra al doble: la caja crece alrededor de su centro.
            assert!(m.edit_countdown(id, |c| c.style.size *= 2., cx));
            let after = m.source(id).unwrap().rect();
            assert!(after.2 > before.2 * 1.6 && after.3 > before.3 * 1.6, "{before:?} → {after:?}");
            let center = |r: (f32, f32, f32, f32)| (r.0 + r.2 / 2., r.1 + r.3 / 2.);
            let (a, b) = (center(before), center(after));
            assert!((a.0 - b.0).abs() <= 1. && (a.1 - b.1).abs() <= 1.);
            // Una caja escalada a mano conserva su escala al cambiar el texto.
            let source = m.source_mut(id).unwrap();
            (source.w, source.h) = (after.2 / 2., after.3 / 2.);
            assert!(m.edit_countdown(id, |c| c.style.prefix = "Empezamos en".into(), cx));
            let SourceKind::Countdown(c) = &m.source(id).unwrap().kind else { unreachable!() };
            let (w, _) = countdown_size(c).unwrap();
            let scaled = m.source(id).unwrap().w;
            assert!((scaled - w / 2.).abs() <= 1., "{scaled} ≈ {}", w / 2.);
        });
        main.update(cx, |m, _| m.engine.shutdown());
    }

    #[gpui_kit::test]
    fn countdown_starts_and_resets_when_shown(cx: &mut TestAppContext) {
        let (_, main) = open(cx);
        main.update(cx, |m, cx| {
            let countdown = crate::config::Countdown { duration_secs: 60, ..Default::default() };
            let id = m.add_source("Cuenta".into(), SourceKind::Countdown(countdown), cx);
            let state = |m: &crate::ui::main_view::MainView| match &m.source(id).unwrap().kind {
                SourceKind::Countdown(c) => c.state,
                _ => unreachable!(),
            };
            let set_visible = |m: &mut crate::ui::main_view::MainView, cx: &mut _, on| {
                m.source_mut(id).unwrap().visible = on;
                m.scene_changed(cx);
            };
            let paused = CountdownState::Paused { remaining_ms: 5_000 };
            let pause = |m: &mut crate::ui::main_view::MainView, cx: &mut _| {
                m.edit_countdown(id, |c| c.state = paused, cx);
            };
            assert_eq!(state(m), CountdownState::Stopped, "crearla no es mostrarla");

            // Ocultar y mostrar: vuelve a empezar desde la duración completa.
            pause(m, cx);
            set_visible(m, cx, false);
            assert_eq!(state(m), paused, "ocultarla no la toca");
            set_visible(m, cx, true);
            let CountdownState::Running { ends_at_ms } = state(m) else { panic!("debería estar en marcha") };
            assert!(ends_at_ms >= crate::config::now_ms() + 55_000);

            // Cambiar a otra escena y volver también cuenta como mostrarla.
            pause(m, cx);
            let home = m.config.active_scene;
            m.add_scene(cx);
            assert_eq!(m.source(id), None);
            m.config.active_scene = home;
            m.scene_changed(cx);
            assert!(matches!(state(m), CountdownState::Running { .. }));

            // Sólo reiniciar: queda parada con la duración completa.
            m.edit_countdown(id, |c| c.auto_start = false, cx);
            pause(m, cx);
            set_visible(m, cx, false);
            set_visible(m, cx, true);
            assert_eq!(state(m), CountdownState::Stopped);

            // Ninguna de las dos: se queda como estaba.
            m.edit_countdown(id, |c| c.auto_reset = false, cx);
            pause(m, cx);
            set_visible(m, cx, false);
            set_visible(m, cx, true);
            assert_eq!(state(m), paused);
        });
        main.update(cx, |m, _| m.engine.shutdown());
    }
}

#[gpui_kit::test]
fn video_source_editor_renders(cx: &mut TestAppContext) {
    let (handle, main) = open(cx);
    // Ruta inexistente: el reproductor lo avisa y no abre nada.
    let kind = SourceKind::Video { path: "/no/existe.mp4".into(), looping: true, muted: false };
    cx.update_window(handle, |_, window, cx| {
        main.update(cx, |m, cx| {
            let id = m.add_source("Clip".into(), kind, cx);
            dialogs::edit_source(m, id, window, cx);
        });
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        frame(window, cx);
        assert!(window.has_active_dialog(cx), "el editor del vídeo debe abrirse");
        window.close_dialog(cx);
    })
    .unwrap();
    main.update(cx, |m, _| m.engine.shutdown());
}

/// Las columnas cacheadas se maquetan como raíz: deben ocupar su columna (ni
/// más ni menos) y la barra de estado todo el ancho de la ventana.
#[gpui_kit::test]
#[cfg_attr(not(debug_assertions), ignore = "los selectores de depuración sólo existen en debug")]
fn cached_dock_panels_fill_their_columns(cx: &mut TestAppContext) {
    let (handle, shell) = open_shell(cx, test_config());
    cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
    let columns = shell.read_with(cx, |shell, cx| shell.dock_columns(cx));
    let sizes: Vec<f32> = columns.read_with(cx, |c, _| c.sizes().iter().map(|w| f32::from(*w)).collect());
    let main = shell.read_with(cx, |shell, _| shell.main().clone());
    let mut cx = gpui_kit::VisualTestContext::from_window(handle, cx);
    let width = |cx: &mut gpui_kit::VisualTestContext, selector: &'static str| {
        f32::from(cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector}")).size.width)
    };
    // Cada panel ocupa su columna menos 4 + 4 px de separación.
    for (ix, title) in ["Escenas", "Fuentes", "Mezclador de audio", "Destinos", "Controles"].into_iter().enumerate() {
        let selector: &'static str = Box::leak(format!("panel-{title}").into_boxed_str());
        assert_eq!(width(&mut cx, selector), sizes[ix] - 8., "{title}: {sizes:?}");
    }
    // Controles: además, 12 + 12 de margen.
    assert_eq!(width(&mut cx, "toggle-stream"), sizes[4] - 32., "{sizes:?}");
    assert!(width(&mut cx, "mixer-mic-device") <= sizes[2] - 32., "{sizes:?}");
    let window_width = cx.update(|window, _| f32::from(window.viewport_size().width));
    assert_eq!(width(&mut cx, "status-bar"), window_width);
    main.update(&mut cx, |m, _| m.engine.shutdown());
}

/// El indicador de GPU abre su panel; los avisos se pintan y sus botones
/// arreglan lo que dicen.
#[gpui_kit::test]
#[cfg_attr(not(debug_assertions), ignore = "los selectores de depuración sólo existen en debug")]
fn gpu_panel_explains_and_fixes(cx: &mut TestAppContext) {
    use crate::config::{Canvas, EncoderKind};
    use crate::engine::gpu::{EncoderStatus, Fix, Renderer};
    let (handle, main) = open(cx);
    main.update(cx, |m, _| {
        m.config.output.encoder = EncoderKind::H264Software;
        m.stats.gpu.renderer = Renderer::Failed;
        m.stats.gpu.utilization = Some(97.);
        m.stats.gpu.utilization_avg = Some(97.);
        m.stats.gpu.low_power_mode = true;
        m.stats.encoders =
            vec![EncoderStatus { canvas: Canvas::Main, kind: EncoderKind::H264Software, hardware: Some(false), detail: None }];
    });
    cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
    let mut vcx = gpui_kit::VisualTestContext::from_window(handle, cx);
    let bounds = vcx.debug_bounds("gpu-status").expect("indicador de GPU en la barra de estado");
    vcx.simulate_click(bounds.center(), gpui_kit::Modifiers::none());
    cx.update_window(handle, |_, window, cx| {
        frame(window, cx);
        assert!(window.has_active_dialog(cx), "el clic abre el panel");
        gpu::apply(Fix::UseHardwareEncoder, &main, window, cx);
        frame(window, cx);
        gpu::apply(Fix::OpenVideoSettings, &main, window, cx);
        frame(window, cx);
        assert!(window.has_active_dialog(cx), "cierra el panel y abre Ajustes → Vídeo");
        window.close_all_dialogs(cx);
    })
    .unwrap();
    main.update(cx, |m, _| {
        assert_eq!(m.config.output.encoder, EncoderKind::H264Hardware);
        m.engine.shutdown();
    });
}

/// Ajustes → Emisión con Twitch Enhanced Broadcasting activado, en pleno
/// directo y con Twitch emitiendo normal porque no estaba disponible.
#[gpui_kit::test]
fn renders_twitch_enhanced_settings(cx: &mut TestAppContext) {
    use crate::engine::enhanced::EnhancedState;
    let (handle, main) = open(cx);
    for state in [
        EnhancedState::Preparing,
        EnhancedState::Active { summary: "1080p H.264 · 720p H.264".into(), warning: Some("Aviso".into()) },
        EnhancedState::Fallback("GPU no soportada".into()),
    ] {
        main.update(cx, |m, _| {
            m.config.vertical.enabled = true;
            let twitch = m.config.destinations.iter_mut().find(|d| d.platform == Platform::Twitch).unwrap();
            twitch.enhanced = true;
            twitch.bandwidth_test = true;
            twitch.enabled = true;
            twitch.key = "live_x".into();
            m.stats.streaming = true;
            m.stats.enhanced = Some(state);
        });
        cx.update_window(handle, |_, window, cx| {
            main.update(cx, |m, cx| settings::open_tab(m, 0, window, cx));
            frame(window, cx);
            assert!(window.has_active_dialog(cx));
            window.close_dialog(cx);
            frame(window, cx);
        })
        .unwrap();
    }
    main.update(cx, |m, _| m.engine.shutdown());
}
