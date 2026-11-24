//! Deshacer y rehacer, copiar y pegar, y columnas redimensionables del panel inferior.

use super::{frame, open, test_config};
use crate::config::SourceKind;
use crate::ui::main_view::Shell;
use gpui_kit::{AppContext as _, Bounds, TestAppContext, WindowBounds, WindowOptions, px, size};

#[gpui_kit::test]
fn undo_and_redo_canvas_scene_and_source_edits(cx: &mut TestAppContext) {
    let (handle, main) = open(cx);
    main.update(cx, |m, cx| {
        let first = m.config.active_scene;
        assert!(!m.can_undo());
        let id = m.add_source("Color".into(), SourceKind::Color { rgb: 0x112233 }, cx);
        m.fit_to_canvas(id, cx); // Parte de «añadir»: no es un paso aparte.
        m.test_drag((960., 540.), (1060., 640.), false, cx);
        m.source_mut(id).unwrap().visible = false;
        m.scene_changed(cx);

        m.undo(cx);
        assert!(m.source(id).unwrap().visible);
        m.undo(cx);
        assert_eq!(m.source(id).unwrap().x, 0., "deshace el arrastre en el lienzo");
        assert_eq!(m.selected, Some(id), "selecciona lo que ha cambiado");
        m.undo(cx);
        assert!(m.source(id).is_none(), "deshace añadir la fuente");
        assert!(!m.can_undo());

        m.redo(cx);
        m.redo(cx);
        m.redo(cx);
        assert!(!m.can_redo());
        let s = m.source(id).unwrap();
        assert_eq!((s.x, s.visible), (100., false));

        // Escenas: crear y renombrar.
        m.add_scene(cx);
        let second = m.config.active_scene;
        m.rename_scene("Pantalla completa".into(), cx);
        m.undo(cx);
        assert_eq!(m.config.active_scene().name, "Escena 2");
        m.undo(cx);
        assert_eq!(m.config.scenes.len(), 1);
        assert_eq!(m.config.active_scene, first, "vuelve a la escena que había");
        m.redo(cx);
        assert_eq!(m.config.active_scene, second);
    });
    cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
}

#[gpui_kit::test]
fn copy_and_paste_sources_and_scenes(cx: &mut TestAppContext) {
    let (handle, main) = open(cx);
    cx.update_window(handle, |_, window, cx| {
        main.update(cx, |m, cx| {
            let first = m.config.active_scene;
            let id = m.add_source("Color".into(), SourceKind::Color { rgb: 0x112233 }, cx);
            assert!(!m.has_clip());

            m.copy_source(id, window, cx);
            m.paste(cx);
            let sources = &m.config.active_scene().sources;
            assert_eq!(sources.len(), 2);
            let copy = &sources[1];
            assert_ne!(copy.id, id);
            assert_eq!(copy.name, "Color (copia)");
            assert_eq!((copy.x, copy.y), (24., 24.), "desplazada para que se vea");
            assert_eq!(m.selected, Some(copy.id));
            let original_ids = [id, copy.id];

            m.copy_scene(first, window, cx);
            m.paste(cx);
            assert_eq!(m.config.scenes.len(), 2);
            assert_ne!(m.config.active_scene, first);
            let pasted = m.config.active_scene();
            assert_eq!(pasted.name, "Escena (copia)");
            assert_eq!(pasted.sources.len(), 2);
            assert!(pasted.sources.iter().all(|s| !original_ids.contains(&s.id)), "ids nuevos");
            assert_ne!(pasted.sources[0].id, pasted.sources[1].id);

            // Pegar también se deshace.
            m.undo(cx);
            assert_eq!(m.config.scenes.len(), 1);
            assert_eq!(m.config.active_scene, first);
            m.undo(cx);
            assert_eq!(m.config.active_scene().sources.len(), 1);
        });
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
}

#[gpui_kit::test]
fn dock_columns_resize_and_are_remembered(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        cx.set_reduce_motion(true);
    });
    let mut config = test_config();
    config.ui.dock_columns = vec![260., 300., 300., 300., 220.];
    let (handle, shell) = cx
        .update(|cx| {
            let bounds = Bounds::centered(None, size(px(1320.), px(860.)), cx);
            let options = WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() };
            gpui_kit::open_window(options, cx, |window, cx| cx.new(|cx| Shell::new(config, window, cx)))
        })
        .expect("open window");
    for _ in 0..2 {
        cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
    }
    let (main, columns) = shell.read_with(cx, |shell, cx| (shell.main().clone(), shell.dock_columns(cx)));

    // Se restauran los anchos guardados: las columnas fijas tal cual y el resto llena la ventana.
    let sizes: Vec<f32> = columns.read_with(cx, |c, _| c.sizes().iter().map(|w| f32::from(*w)).collect());
    assert_eq!(sizes.len(), 5);
    assert_eq!((sizes[0], sizes[4]), (260., 220.), "{sizes:?}");
    assert!((sizes.iter().sum::<f32>() - (1320. - 8.)).abs() <= 1., "{sizes:?}");
    assert!((sizes[1] - sizes[2]).abs() <= 1. && (sizes[2] - sizes[3]).abs() <= 1., "{sizes:?}");

    // Arrastrar un divisor guarda los anchos; los mínimos se respetan.
    cx.update_window(handle, |_, window, cx| {
        columns.update(cx, |c, cx| c.resize_panel(0, px(320.), window, cx));
    })
    .unwrap();
    let saved = main.read_with(cx, |m, _| m.config.ui.dock_columns.clone());
    assert_eq!(saved[0], 320., "{saved:?}");
    cx.update_window(handle, |_, window, cx| {
        columns.update(cx, |c, cx| c.resize_panel(0, px(20.), window, cx));
        frame(window, cx);
    })
    .unwrap();
    let saved = main.read_with(cx, |m, _| m.config.ui.dock_columns.clone());
    assert_eq!(saved[0], 140., "{saved:?}");
    main.update(cx, |m, _| m.engine.shutdown());
}
