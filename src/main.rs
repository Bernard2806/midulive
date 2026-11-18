mod config;
mod engine;
mod obs_import;
mod selftest;
mod twitch;
mod youtube;
mod ui;

struct StderrLog;

impl log::Log for StderrLog {
    fn enabled(&self, meta: &log::Metadata) -> bool {
        meta.level() <= log::Level::Warn || meta.target().starts_with("midulive")
    }
    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            eprintln!("[{}] {}", record.level(), record.args());
        }
    }
    fn flush(&self) {}
}

fn main() {
    // WebKit (fuentes de navegador) usa en este proceso su propio asignador, cuyo
    // hilo de limpieza suspende periódicamente todos los hilos (también los de
    // audio y composición) y gasta ~1,5 puntos de CPU con una página abierta. Con
    // el `malloc` del sistema no existe ese hilo. Sólo afecta a este proceso (la
    // página se ejecuta en el suyo) y antes de crear ningún otro hilo.
    if std::env::var_os("Malloc").is_none() {
        // SAFETY: todavía no hay más hilos que puedan leer el entorno.
        unsafe { std::env::set_var("Malloc", "1") };
    }
    let _ = log::set_logger(&StderrLog).map(|()| log::set_max_level(log::LevelFilter::Info));
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--import-obs") {
        std::process::exit(obs_import::cli(&args));
    }
    if args.iter().any(|a| a == "--selftest") {
        // La prueba corre en un hilo; el principal atiende el run loop como en la app real
        // (AVFoundation lo necesita para entregar muestras).
        std::thread::spawn(move || std::process::exit(selftest::run(&args)));
        // Las fuentes de navegador necesitan NSApplication (sin icono en el Dock).
        if let Some(mtm) = objc2::MainThreadMarker::new() {
            let app = objc2_app_kit::NSApplication::sharedApplication(mtm);
            app.setActivationPolicy(objc2_app_kit::NSApplicationActivationPolicy::Accessory);
        }
        objc2_core_foundation::CFRunLoop::run();
        return;
    }
    ui::run();
}
