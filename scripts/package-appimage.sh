#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

VERSION="$(awk -F'"' '/^version =/{print $2; exit}' Cargo.toml)"
ARCH="$(uname -m)"
DIST_DIR="$ROOT/dist"
APPDIR="$DIST_DIR/CachyCast.AppDir"
TOOLS_DIR="$DIST_DIR/.tools"
OUT_APPIMAGE="$DIST_DIR/CachyCast-${VERSION}-${ARCH}.AppImage"

echo "==> Building CachyCast v${VERSION} (${ARCH}) in release mode..."
# Bounded jobs + no fat LTO keeps peak RAM low (~1.5-2 GiB) on 16 GiB machines
# while keeping full opt-level=3 + stripped release binary performance.
CARGO_PROFILE_RELEASE_LTO="${CARGO_PROFILE_RELEASE_LTO:-false}" \
CARGO_PROFILE_RELEASE_CODEGEN_UNITS="${CARGO_PROFILE_RELEASE_CODEGEN_UNITS:-8}" \
cargo build --release --jobs "${CARGO_BUILD_JOBS:-2}" --bin cachycast

echo "==> Assembling AppDir at $APPDIR..."
rm -rf "$APPDIR"
mkdir -p \
    "$APPDIR/usr/bin" \
    "$APPDIR/usr/share/applications" \
    "$APPDIR/usr/share/icons/hicolor/256x256/apps" \
    "$APPDIR/usr/share/doc/cachycast"

install -m 0755 "$ROOT/target/release/cachycast" "$APPDIR/usr/bin/cachycast"

# Original CachyCast icons
ICON_SRC="$ROOT/docs/icon.png"
if [[ ! -f "$ICON_SRC" ]]; then
    ICON_SRC="$ROOT/web/img/icon.png"
fi
install -m 0644 "$ICON_SRC" "$APPDIR/cachycast.png"
install -m 0644 "$ICON_SRC" "$APPDIR/.DirIcon"
install -m 0644 "$ICON_SRC" "$APPDIR/usr/share/icons/hicolor/256x256/apps/cachycast.png"

# Licenses & legal notices (GPL-3.0 + Section 7 attribution)
install -m 0644 "$ROOT/LICENSE" "$APPDIR/usr/share/doc/cachycast/LICENSE"
install -m 0644 "$ROOT/NOTICE.md" "$APPDIR/usr/share/doc/cachycast/NOTICE.md"
install -m 0644 "$ROOT/TRADEMARKS.md" "$APPDIR/usr/share/doc/cachycast/TRADEMARKS.md"
install -m 0644 "$ROOT/THIRD_PARTY_LICENSES.md" "$APPDIR/usr/share/doc/cachycast/THIRD_PARTY_LICENSES.md"

# Desktop entry (distinct ID io.github.bernard2806.cachycast)
cat > "$APPDIR/io.github.bernard2806.cachycast.desktop" <<'EOF'
[Desktop Entry]
Type=Application
Name=CachyCast
GenericName=Live Streaming & Recording Studio
Comment=Native Rust live streaming and recording studio for Linux (CachyOS / Arch). Based on Midulive by midudev.
Exec=cachycast %U
Icon=cachycast
Terminal=false
Categories=AudioVideo;Video;Recorder;
StartupNotify=true
StartupWMClass=cachycast
EOF
cp "$APPDIR/io.github.bernard2806.cachycast.desktop" "$APPDIR/usr/share/applications/io.github.bernard2806.cachycast.desktop"

if command -v desktop-file-validate >/dev/null 2>&1; then
    desktop-file-validate "$APPDIR/io.github.bernard2806.cachycast.desktop"
fi

# AppRun optimized for CachyOS / Arch Linux & rolling distros:
# Keep system glibc, Vulkan ICDs, PipeWire, Wayland, and GStreamer plugins
# directly from the host so hardware encoders (NVENC/VAAPI) and CachyOS
# x86-64-v3/v4 system libraries work with zero ABI conflicts.
cat > "$APPDIR/AppRun" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail

HERE="$(dirname "$(readlink -f "$0")")"
export APPDIR="$HERE"
export PATH="$HERE/usr/bin:${PATH:-/usr/bin:/bin}"
export XDG_DATA_DIRS="$HERE/usr/share:${XDG_DATA_DIRS:-/usr/local/share:/usr/share}"

# Ensure GStreamer discovers host plugins cleanly on Arch/CachyOS and Debian/Fedora
if [[ -z "${GST_PLUGIN_SYSTEM_PATH_1_0:-}" ]]; then
    GST_DIRS=""
    for d in /usr/lib/gstreamer-1.0 /usr/lib64/gstreamer-1.0 /usr/lib/x86_64-linux-gnu/gstreamer-1.0; do
        if [[ -d "$d" ]]; then
            GST_DIRS="${GST_DIRS:+${GST_DIRS}:}${d}"
        fi
    done
    if [[ -n "$GST_DIRS" ]]; then
        export GST_PLUGIN_SYSTEM_PATH_1_0="$GST_DIRS"
    fi
fi

exec "$HERE/usr/bin/cachycast" "$@"
EOF
chmod 0755 "$APPDIR/AppRun"

# Obtain appimagetool (prefer host installation, fallback to official AppImage)
APPIMAGETOOL=""
if command -v appimagetool >/dev/null 2>&1; then
    APPIMAGETOOL="$(command -v appimagetool)"
else
    mkdir -p "$TOOLS_DIR"
    TOOL_BIN="$TOOLS_DIR/appimagetool-${ARCH}.AppImage"
    if [[ ! -x "$TOOL_BIN" ]]; then
        echo "==> Downloading official appimagetool for ${ARCH}..."
        curl -fL --retry 3 \
            "https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-${ARCH}.AppImage" \
            -o "$TOOL_BIN"
        chmod +x "$TOOL_BIN"
    fi
    APPIMAGETOOL="$TOOL_BIN"
fi

echo "==> Packaging AppImage: $OUT_APPIMAGE..."
rm -f "$OUT_APPIMAGE" "${OUT_APPIMAGE}.sha256"
if [[ "$APPIMAGETOOL" == *.AppImage ]]; then
    ARCH="$ARCH" "$APPIMAGETOOL" --appimage-extract-and-run --no-appstream "$APPDIR" "$OUT_APPIMAGE"
else
    ARCH="$ARCH" "$APPIMAGETOOL" --no-appstream "$APPDIR" "$OUT_APPIMAGE"
fi

chmod +x "$OUT_APPIMAGE"
(cd "$DIST_DIR" && sha256sum "$(basename "$OUT_APPIMAGE")" > "$(basename "$OUT_APPIMAGE").sha256")

echo "==> Done!"
ls -lh "$OUT_APPIMAGE" "${OUT_APPIMAGE}.sha256"
