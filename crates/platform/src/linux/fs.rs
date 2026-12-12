//! Operaciones con archivos en Linux (`renameat2` RENAME_EXCHANGE y `access`).

use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

fn c_path(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "la ruta contiene un byte nulo"))
}

/// Intercambia de forma atómica lo que hay en `a` y en `b` mediante `renameat2(RENAME_EXCHANGE)`.
pub fn swap(a: &Path, b: &Path) -> io::Result<()> {
    let (a, b) = (c_path(a)?, c_path(b)?);
    // SAFETY: `a` y `b` son cadenas C terminadas en nulo válidas durante la syscall;
    // `AT_FDCWD` y `RENAME_EXCHANGE` son constantes estándar del kernel Linux.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            a.as_ptr(),
            libc::AT_FDCWD,
            b.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Si el usuario puede escribir en `path`.
pub fn is_writable(path: &Path) -> bool {
    let Ok(path) = c_path(path) else { return false };
    // SAFETY: `path` es una cadena C terminada en nulo; `access` sólo la lee.
    unsafe { libc::access(path.as_ptr(), libc::W_OK) == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swaps_folders() {
        let dir = std::env::temp_dir().join(format!("midulive-swap-{}", std::process::id()));
        let (a, b) = (dir.join("a"), dir.join("b"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(a.join("version"), "1").unwrap();
        std::fs::write(b.join("version"), "2").unwrap();
        swap(&a, &b).unwrap();
        assert_eq!(std::fs::read_to_string(a.join("version")).unwrap(), "2");
        assert_eq!(std::fs::read_to_string(b.join("version")).unwrap(), "1");
        assert!(swap(&a, &dir.join("missing")).is_err());
        assert!(is_writable(&dir));
        assert!(!is_writable(Path::new("/proc")));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
