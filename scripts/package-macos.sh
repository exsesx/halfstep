#!/bin/sh
set -eu

project_root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$project_root"

if [ "$(uname -s)" != "Darwin" ] || [ "$(uname -m)" != "arm64" ]; then
    printf '%s\n' 'Packaging currently requires an Apple Silicon Mac.' >&2
    exit 1
fi

export CARGO_TERM_COLOR=never
export MACOSX_DEPLOYMENT_TARGET=15.0
/usr/bin/xcrun --find actool >/dev/null

package_id=$(cargo pkgid --locked -p halfstep)
package_version=${package_id##*@}
if ! printf '%s\n' "$package_version" | grep -Eq '^(0|[1-9][0-9]{0,3})\.(0|[1-9][0-9]?)\.(0|[1-9][0-9]?)$'; then
    printf '%s\n' 'Packaging requires a numeric major.minor.patch version (at most 4.2.2 digits), without prerelease or build metadata.' >&2
    exit 1
fi

metadata=$(cargo metadata --locked --format-version 1 --no-deps)
target_dir=$(printf '%s' "$metadata" | python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')

notary_profile=${HALFSTEP_NOTARY_PROFILE:-}
# Keychain and privacy grants follow the designated requirement. Prefer a stable
# certificate; ad-hoc signatures identify a different app after every rebuild.
signing_identity=${HALFSTEP_CODESIGN_IDENTITY:-}
if [ -z "$signing_identity" ]; then
    if [ -n "$notary_profile" ]; then
        printf '%s\n' 'Notarization requires a Developer ID Application identity; set HALFSTEP_CODESIGN_IDENTITY.' >&2
        exit 1
    fi

    identity_listing=$(/usr/bin/security find-identity -v -p codesigning)
    development_identities=$(printf '%s\n' "$identity_listing" |
        awk '/"Apple Development: / { print $2 }' | sort -u)
    case $(printf '%s\n' "$development_identities" | awk 'NF { count++ } END { print count+0 }') in
        1) signing_identity=$development_identities ;;
        *) signing_identity=- ;;
    esac
fi
if [ "$signing_identity" = - ]; then
    if [ "${HALFSTEP_REQUIRE_SIGNING_IDENTITY:-0}" != 0 ] || [ -n "$notary_profile" ]; then
        printf '%s\n' 'A certificate signing identity is required; set HALFSTEP_CODESIGN_IDENTITY.' >&2
        exit 1
    fi

    printf '%s\n' \
        'Warning: ad-hoc signing. Keychain will ask again after every rebuild.' \
        'Set HALFSTEP_CODESIGN_IDENTITY to a stable code signing identity to avoid it.' >&2
fi
if [ -n "$notary_profile" ]; then
    /usr/bin/xcrun --find notarytool >/dev/null
    /usr/bin/xcrun --find stapler >/dev/null
fi

# Encoded flags preserve paths containing spaces and any caller-supplied flags.
# Scope remapping to packaging; normal development builds keep their local paths.
CARGO_ENCODED_RUSTFLAGS=$(python3 - "$project_root" <<'PY'
import os
from pathlib import Path
import sys

separator = "\x1f"
encoded = os.environ.get("CARGO_ENCODED_RUSTFLAGS")
flags = encoded.split(separator) if encoded is not None else os.environ.get("RUSTFLAGS", "").split()
flags = [flag for flag in flags if flag]
home = Path.home().resolve()
cargo_home = Path(os.environ.get("CARGO_HOME", home / ".cargo")).resolve()
for source, destination in [
    (home, "/home"),
    (cargo_home / "registry", "/cargo/registry"),
    (Path(sys.argv[1]).resolve(), "/halfstep"),
]:
    flags.append(f"--remap-path-prefix={source}={destination}")

print(separator.join(flags), end="")
PY
)
export CARGO_ENCODED_RUSTFLAGS
# Settings > About names the commit a packaged build came from.
if commit=$(git rev-parse --short HEAD 2>/dev/null); then
    if [ -n "$(git status --porcelain)" ]; then
        commit="$commit-dirty"
    fi
    export HALFSTEP_COMMIT="$commit"
else
    unset HALFSTEP_COMMIT
fi
# An explicit target also keeps these release-only flags off host build tools.
cargo build --locked --release --target aarch64-apple-darwin -p halfstep

bundle=dist/Halfstep.app
# Start clean so files from an earlier build are never signed into the bundle,
# and a failed run leaves no earlier zip that looks current.
rm -rf "$bundle"
rm -f dist/Halfstep-macos-arm64.zip
mkdir -p "$bundle/Contents/MacOS" "$bundle/Contents/Resources"
cp "$target_dir/aarch64-apple-darwin/release/halfstep" "$bundle/Contents/MacOS/halfstep"
cp packaging/macos/Info.plist "$bundle/Contents/Info.plist"
cp LICENSE "$bundle/Contents/Resources/LICENSE"
python3 scripts/third-party-notices.py --output "$bundle/Contents/Resources/THIRD_PARTY_NOTICES.md"
# The standard library is linked too; the toolchain ships its notices.
cp "$(rustc --print sysroot)/share/doc/rust/COPYRIGHT-library.html" \
    "$bundle/Contents/Resources/RUST_STANDARD_LIBRARY_COPYRIGHT.html"
/usr/libexec/PlistBuddy -c "Set :CFBundleShortVersionString $package_version" "$bundle/Contents/Info.plist"
/usr/libexec/PlistBuddy -c "Set :CFBundleVersion $package_version" "$bundle/Contents/Info.plist"
icon_info="$target_dir/halfstep-icon-info.plist"
/usr/bin/xcrun actool packaging/macos/Halfstep.icon \
    --compile "$bundle/Contents/Resources" \
    --platform macosx \
    --minimum-deployment-target 15.0 \
    --target-device mac \
    --app-icon Halfstep \
    --output-partial-info-plist "$icon_info" \
    --output-format human-readable-text \
    --warnings --notices
/usr/libexec/PlistBuddy -c "Merge \"$icon_info\"" "$bundle/Contents/Info.plist"
/usr/bin/plutil -lint "$bundle/Contents/Info.plist"

if [ "$signing_identity" = - ]; then
    /usr/bin/codesign --force --sign - "$bundle"
else
    # A secure timestamp needs the network, and only notarization requires one.
    timestamp=--timestamp=none
    if [ -n "$notary_profile" ]; then
        timestamp=--timestamp
    fi

    /usr/bin/codesign --force --sign "$signing_identity" --options runtime "$timestamp" \
        --entitlements packaging/macos/Halfstep.entitlements.plist "$bundle"
fi
/usr/bin/codesign --verify --strict "$bundle"

if [ -n "$notary_profile" ]; then
    # Submit an unstapled archive, then create the final zip from the stapled app.
    notary_dir=$(mktemp -d "${TMPDIR:-/tmp}/halfstep-notary.XXXXXX")
    trap 'rm -rf "$notary_dir"' EXIT HUP INT TERM
    /usr/bin/ditto -c -k --sequesterRsrc --keepParent "$bundle" "$notary_dir/Halfstep.zip"
    /usr/bin/xcrun notarytool submit "$notary_dir/Halfstep.zip" \
        --keychain-profile "$notary_profile" --wait
    /usr/bin/xcrun stapler staple "$bundle"
    /usr/bin/xcrun stapler validate "$bundle"
else
    printf '%s\n' 'Notarization skipped: HALFSTEP_NOTARY_PROFILE is not configured.'
fi
# Updating files in an existing bundle does not change its root modification time.
# Refresh it so Launch Services notices rebuilt metadata and icon resources.
/usr/bin/touch "$bundle"
/usr/bin/ditto -c -k --sequesterRsrc --keepParent "$bundle" dist/Halfstep-macos-arm64.zip

printf 'App bundle: %s/%s\n' "$project_root" "$bundle"
/usr/bin/codesign --display --requirements - "$bundle" 2>/dev/null | sed -n 's/^designated => /Designated requirement: /p'
if [ -n "$notary_profile" ]; then
    printf '%s\n' 'Notarized and stapled. Ready for distribution.'
else
    printf '%s\n' 'Signed for local testing. Not notarized or ready for distribution.'
fi
