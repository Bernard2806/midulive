#!/bin/sh
# Publica una versión de Midulive en GitHub Releases.
#
#   ./scripts/release.sh 0.2.0           sube la versión, etiqueta, compila y publica
#   ./scripts/release.sh 0.2.0 --draft   igual, pero deja la release en borrador
#   ./scripts/release.sh --dry-run       sólo compila y empaqueta la versión actual en dist/
#
# Pasos: comprueba que el árbol está limpio, en main y al día con origin; pone la
# versión en Cargo.toml; compila con `bundle.sh --no-install`; firma (y notariza si
# se puede); empaqueta dist/Midulive-X.Y.Z-macos-arm64.zip con su .sha256; hace el
# commit «chore(release): vX.Y.Z» y la etiqueta vX.Y.Z; sube rama y etiqueta, y crea
# la release con notas sacadas de los commits desde la versión anterior.
#
# Firma: con un certificado «Developer ID Application» en el llavero y un perfil de
# notarytool en MIDULIVE_NOTARY_PROFILE (`xcrun notarytool store-credentials`), la app
# se firma con hardened runtime, se notariza y se grapa: abre sin avisos en cualquier
# Mac. Sin ellos se publica con la firma de bundle.sh y macOS pide confirmación la
# primera vez que se abre (las notas de la release lo explican).
set -eu
cd "$(dirname "$0")/.."

die() { echo "Error: $*" >&2; exit 1; }

DRY=0
DRAFT=""
VERSION=""
for arg in "$@"; do
	case $arg in
	--dry-run) DRY=1 ;;
	--draft) DRAFT="--draft" ;;
	-*) die "opción desconocida: $arg" ;;
	*) VERSION=$arg ;;
	esac
done

CURRENT=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
if [ "$DRY" = 1 ]; then
	VERSION=$CURRENT
else
	[ -n "$VERSION" ] || die "falta la versión (p. ej. ./scripts/release.sh 0.2.0)"
	echo "$VERSION" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$' || die "versión no válida: $VERSION"
fi
TAG="v$VERSION"
APP=dist/Midulive.app
ZIP="dist/Midulive-$VERSION-macos-arm64.zip"

# Sin Client ID de Twitch la app publicada no podría iniciar sesión en Twitch.
if [ -z "${MIDULIVE_TWITCH_CLIENT_ID:-}" ] && ! grep -Eq '^MIDULIVE_TWITCH_CLIENT_ID=.+' .env.local 2>/dev/null; then
	die "falta MIDULIVE_TWITCH_CLIENT_ID (en el entorno o en .env.local)"
fi

if [ "$DRY" = 0 ]; then
	[ -z "$(git status --porcelain)" ] || die "hay cambios sin commit"
	[ "$(git rev-parse --abbrev-ref HEAD)" = main ] || die "las releases salen de main"
	git fetch --quiet origin main
	git merge-base --is-ancestor origin/main HEAD || die "main va por detrás de origin/main"
	git rev-parse -q --verify "refs/tags/$TAG" >/dev/null && die "la etiqueta $TAG ya existe"
	gh auth status >/dev/null 2>&1 || die "gh no tiene sesión (gh auth login)"
	PREVIOUS=$(git describe --tags --abbrev=0 --match 'v[0-9]*' 2>/dev/null || true)
	if [ "$VERSION" != "$CURRENT" ]; then
		sed -i '' "1,/^version = /s/^version = \".*\"/version = \"$VERSION\"/" Cargo.toml
		trap 'echo "Ha fallado: deshaz la versión con: git checkout Cargo.toml Cargo.lock" >&2' EXIT
	fi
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
echo "Paquete: $ZIP"

[ "$DRY" = 1 ] && exit 0

if [ "$VERSION" != "$CURRENT" ]; then
	git add Cargo.toml Cargo.lock
	git commit --quiet -m "chore(release): $TAG"
fi
trap - EXIT
git tag -a "$TAG" -m "Midulive $VERSION"

# Notas: los commits desde la versión anterior, por tipo.
NOTES=$(mktemp)
RANGE=${PREVIOUS:+$PREVIOUS..}HEAD
section() {
	lines=$(git log --format=%s "$RANGE" | grep -E "^$1(\(|:)" | sed -E 's/^[a-z]+(\([^)]*\))?!?: /- /' || true)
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

git push --quiet origin main
git push --quiet origin "$TAG"
gh release create "$TAG" "$ZIP" "$ZIP.sha256" --verify-tag --title "Midulive $VERSION" --notes-file "$NOTES" $DRAFT
rm -f "$NOTES"
