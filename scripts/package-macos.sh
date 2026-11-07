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
target=aarch64-apple-darwin
cargo build --locked --release --target "$target" -p halfstep

package_id=$(cargo pkgid --locked -p halfstep)
package_version=${package_id##*@}
case "$package_version" in
    [0-9]*.[0-9]*.[0-9]*) ;;
    *)
        printf '%s\n' 'Could not read the halfstep package version.' >&2
        exit 1
        ;;
esac

target_dir=${CARGO_TARGET_DIR:-target}
bundle=dist/Halfstep.app
# Start clean so files from an earlier build are never signed into the bundle.
rm -rf "$bundle"
mkdir -p "$bundle/Contents/MacOS" "$bundle/Contents/Resources"
cp "$target_dir/$target/release/halfstep" "$bundle/Contents/MacOS/halfstep"
cp packaging/macos/Info.plist "$bundle/Contents/Info.plist"
cp LICENSE "$bundle/Contents/Resources/LICENSE"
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

# Keychain item access and Screen Recording grants follow the signature's designated
# requirement. An ad-hoc signature's requirement is its code hash, so every rebuild
# looks like a new app and Keychain asks again. A certificate-based requirement stays
# the same across rebuilds. Set HALFSTEP_CODESIGN_IDENTITY to a name or SHA-1 hash from
# `security find-identity -v -p codesigning`, or to - for ad-hoc. Without it, the single
# Apple Development identity in the keychain is used when there is exactly one.
signing_identity=${HALFSTEP_CODESIGN_IDENTITY:-}
if [ -z "$signing_identity" ]; then
    development_identities=$(/usr/bin/security find-identity -v -p codesigning |
        awk '/"Apple Development: / { print $2 }')
    case $(printf '%s' "$development_identities" | awk 'END { print NR }') in
        1) signing_identity=$development_identities ;;
        *) signing_identity=- ;;
    esac
fi
if [ "$signing_identity" = - ]; then
    printf '%s\n' \
        'Warning: ad-hoc signing. Keychain will ask again after every rebuild.' \
        'Set HALFSTEP_CODESIGN_IDENTITY to a stable code signing identity to avoid it.' >&2
fi
/usr/bin/codesign --force --sign "$signing_identity" "$bundle"
/usr/bin/codesign --verify --strict "$bundle"
# Updating files in an existing bundle does not change its root modification time.
# Refresh it so Launch Services notices rebuilt metadata and icon resources.
/usr/bin/touch "$bundle"
/usr/bin/ditto -c -k --sequesterRsrc --keepParent "$bundle" dist/Halfstep-macos-arm64.zip

printf 'Local development bundle: %s/%s\n' "$project_root" "$bundle"
/usr/bin/codesign --display --requirements - "$bundle" 2>/dev/null | sed -n 's/^designated => /Designated requirement: /p'
printf '%s\n' 'Signed for local testing. Not notarized or ready for distribution.'
