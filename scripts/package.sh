#!/bin/sh
# Compila, firma y empaqueta la versión de Cargo.toml para publicarla:
#
#   dist/Midulive-X.Y.Z-macos-arm64.zip         la app
#   dist/Midulive-X.Y.Z-macos-arm64.zip.sha256  su suma
#   dist/release-notes.md                       novedades desde la versión anterior
#
# Lo usan la GitHub Action de releases (.github/workflows/release.yml) y
# `./scripts/release.sh --dry-run`.
#
# Firma: con un certificado «Developer ID Application» en el llavero y un perfil de
# notarytool en MIDULIVE_NOTARY_PROFILE (`xcrun notarytool store-credentials`), la app
# se firma con hardened runtime, se notariza y se grapa: abre sin avisos en cualquier
# Mac. Si no, se queda con la firma de bundle.sh (ad-hoc en la Action) y las notas
# explican cómo abrirla la primera vez.
set -eu
cd "$(dirname "$0")/.."

VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
APP=dist/Midulive.app
ZIP="dist/Midulive-$VERSION-macos-arm64.zip"
NOTES=dist/release-notes.md

# Sin Client ID de Twitch la app publicada no podría iniciar sesión en Twitch.
if [ -z "${MIDULIVE_TWITCH_CLIENT_ID:-}" ] && ! grep -Eq '^MIDULIVE_TWITCH_CLIENT_ID=.+' .env.local 2>/dev/null; then
	echo "Error: falta MIDULIVE_TWITCH_CLIENT_ID (en el entorno o en .env.local)" >&2
	exit 1
fi

./scripts/bundle.sh --no-install

NOTARIZED=0
DEVID=$(security find-identity -v -p codesigning | sed -n 's/^ *[0-9]*) \([0-9A-F]\{40\}\) "Developer ID Application.*/\1/p' | head -1)
rm -f "$ZIP" "$ZIP.sha256"
if [ -n "$DEVID" ] && [ -n "${MIDULIVE_NOTARY_PROFILE:-}" ]; then
	codesign --force --options runtime --timestamp --sign "$DEVID" --entitlements resources/entitlements.plist "$APP"
	ditto -c -k --keepParent "$APP" "$ZIP"
	xcrun notarytool submit "$ZIP" --keychain-profile "$MIDULIVE_NOTARY_PROFILE" --wait
	xcrun stapler staple "$APP"
	rm -f "$ZIP"
	NOTARIZED=1
else
	echo "Aviso: sin Developer ID y MIDULIVE_NOTARY_PROFILE la app no va notarizada." >&2
fi
ditto -c -k --keepParent "$APP" "$ZIP"
(cd dist && shasum -a 256 "$(basename "$ZIP")" > "$(basename "$ZIP").sha256")

# Notas: los commits desde la versión anterior, por tipo.
PREVIOUS=$(git describe --tags --abbrev=0 --match 'v[0-9]*' --exclude "v$VERSION" HEAD 2>/dev/null || true)
RANGE=${PREVIOUS:+$PREVIOUS..}HEAD
: > "$NOTES"
section() {
	lines=$(git log --format=%s "$RANGE" | grep -E "^$1(\(|!?:)" | sed -E 's/^[a-z]+(\([^)]*\))?!?: /- /' || true)
	[ -n "$lines" ] && printf '## %s\n\n%s\n\n' "$2" "$lines" >> "$NOTES"
	return 0
}
section feat "New"
section fix "Fixes"
section perf "Performance"
if [ "$NOTARIZED" = 0 ]; then
	cat >> "$NOTES" <<'EOF'
## Install

Unzip and move **Midulive** to Applications. This build is not notarized yet, so macOS blocks the first launch: open it once, then go to **System Settings → Privacy & Security** and click **Open Anyway**. Or, from Terminal:

```sh
xattr -dr com.apple.quarantine /Applications/Midulive.app
```
EOF
else
	printf '## Install\n\nUnzip and move **Midulive** to Applications.\n' >> "$NOTES"
fi
printf '\nRequires macOS 14 or later on Apple Silicon.\n' >> "$NOTES"

echo "Paquete: $ZIP"
echo "Notas: $NOTES"
