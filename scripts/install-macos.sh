#!/bin/sh
set -eu

project_root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$project_root"

source_bundle=dist/Halfstep.app
install_dir=${HALFSTEP_INSTALL_DIR:-/Applications}
target="$install_dir/Halfstep.app"
staging="$install_dir/Halfstep.app.new"

if [ ! -d "$source_bundle" ]; then
    printf '%s\n' "Missing $source_bundle; run 'mise run package' first." >&2
    exit 1
fi

if [ ! -d "$install_dir" ] || [ ! -w "$install_dir" ]; then
    printf '%s\n' "Cannot write to $install_dir." >&2
    exit 1
fi

/usr/bin/codesign --verify --strict "$source_bundle"
bundle_id=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$source_bundle/Contents/Info.plist")

is_running() {
    [ "$(/usr/bin/osascript -e "application id \"$bundle_id\" is running")" = true ]
}

# Copy beside the target first so a failed copy leaves the installed app intact.
rm -rf "$staging"
/usr/bin/ditto "$source_bundle" "$staging"
/usr/bin/codesign --verify --strict "$staging"

# A running copy keeps executing the old binary after its bundle is replaced.
was_running=0
if is_running; then
    was_running=1
    /usr/bin/osascript -e "tell application id \"$bundle_id\" to quit"

    attempts=0
    while is_running; do
        attempts=$((attempts + 1))
        if [ "$attempts" -gt 50 ]; then
            printf '%s\n' 'Halfstep did not quit; close it and run the install again.' >&2
            exit 1
        fi

        sleep 0.2
    done
fi

rm -rf "$target"
mv "$staging" "$target"

if [ "$was_running" = 1 ]; then
    /usr/bin/open "$target"
fi

printf 'Installed: %s\n' "$target"
