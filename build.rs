// Incrusta Info.plist en el binario para que macOS muestre los diálogos de
// permisos (cámara, micrófono) también al ejecutar con `cargo run`, sin bundle.
fn main() {
    let plist = std::path::Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("resources/Info.plist");
    println!("cargo:rerun-if-changed={}", plist.display());
    println!("cargo:rustc-link-arg-bins=-Wl,-sectcreate,__TEXT,__info_plist,{}", plist.display());
}
