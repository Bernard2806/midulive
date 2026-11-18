#!/bin/sh
# Compila en release, genera dist/Midulive.app y lo instala en /Applications.
#
# La firma usa siempre el mismo certificado para que macOS conserve los permisos
# (cámara, micrófono, grabación de pantalla) entre versiones. Por defecto toma la
# primera identidad de firma del llavero; MIDULIVE_SIGN_IDENTITY permite elegir otra.
# Con firma ad-hoc (sin certificado) los permisos se pierden en cada compilación.
#
#   ./scripts/bundle.sh              compila, firma e instala
#   ./scripts/bundle.sh --no-install sólo genera dist/Midulive.app
set -eu
cd "$(dirname "$0")/.."

INSTALL=1
[ "${1:-}" = "--no-install" ] && INSTALL=0

cargo build --release

APP=dist/Midulive.app
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)

rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp target/release/midulive "$APP/Contents/MacOS/midulive"
cp resources/Info.plist "$APP/Contents/Info.plist"
/usr/libexec/PlistBuddy -c "Set :CFBundleShortVersionString $VERSION" "$APP/Contents/Info.plist"
[ -f resources/AppIcon.icns ] && cp resources/AppIcon.icns "$APP/Contents/Resources/AppIcon.icns"

IDENTITY=${MIDULIVE_SIGN_IDENTITY:-$(security find-identity -v -p codesigning | sed -n 's/^ *1) \([0-9A-F]\{40\}\) .*/\1/p')}
if [ -z "$IDENTITY" ]; then
	echo "Aviso: no hay certificado de firma; se usa firma ad-hoc y macOS volverá a pedir los permisos." >&2
	IDENTITY=-
fi
codesign --force --sign "$IDENTITY" --entitlements resources/entitlements.plist "$APP"
echo "Listo: $APP ($VERSION)"

if [ "$INSTALL" = 1 ]; then
	DEST=/Applications/Midulive.app
	rm -rf "$DEST"
	ditto "$APP" "$DEST"
	# Refresca el icono y el registro de la app en Finder, Dock y Launchpad.
	touch "$DEST"
	/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f "$DEST"
	echo "Instalado: $DEST"
fi
