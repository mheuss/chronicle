#!/usr/bin/env bash
#
# Build and sign Chronicle.app from the daemon, MCP helper and UI builds.
#
# Usage:
#   scripts/make-app.sh           # debug build (default)
#   scripts/make-app.sh release   # release build
#   scripts/make-app.sh dist      # release build, then a notarized DMG
#   ASSISTANTS=1 scripts/make-app.sh release   # release build with the assistants feature
#
# Produces: dist/Chronicle.app, and for dist also dist/Chronicle-<version>.dmg
# One-time setup: docs/guides/signing-and-notarization.md

set -euo pipefail

cd "$(dirname "$0")/.."

# The bundle swap at the end is two renames. A run interrupted between them
# leaves the last good bundle only in $PREVIOUS, so put it back before anything
# else can fail.
APP="dist/Chronicle.app"
PREVIOUS="dist/Chronicle.app.previous"
if [ ! -e "$APP" ] && [ -e "$PREVIOUS" ]; then
    mv "$PREVIOUS" "$APP"
fi

CONFIG="${1:-debug}"
case "$CONFIG" in
    debug|release|dist) ;;
    *)
        echo "Unknown config: $CONFIG (expected: debug, release or dist)" >&2
        exit 2
        ;;
esac
BUILD_CONFIG="$CONFIG"
if [ "$CONFIG" = "dist" ]; then
    BUILD_CONFIG="release"
fi
ASSISTANTS="${ASSISTANTS:-0}"
case "$ASSISTANTS" in
    0|1) ;;
    *) echo "ASSISTANTS must be 0 or 1, not '$ASSISTANTS'." >&2; exit 1 ;;
esac
if [ "$ASSISTANTS" = 1 ] && [ "$CONFIG" = "dist" ]; then
    echo "ASSISTANTS=1 can't be used with dist: the assistants feature stays out of shipped builds until CHR-265's checks pass." >&2
    exit 2
fi

GUIDE="docs/guides/signing-and-notarization.md"
DAEMON_ID="dev.heuss.chronicle.daemon"
MCP_ID="dev.heuss.chronicle.mcp"

# The app group ID is defined in five files. If one differs, the UI looks for
# the socket in the wrong place and nothing reports it, so compare them first.
app_group_id_copies() {
    local key=':com.apple.security.application-groups:0'
    printf '%s|%s\n' \
        packaging/ui.entitlements "$(/usr/libexec/PlistBuddy -c "Print $key" packaging/ui.entitlements 2>/dev/null || true)" \
        packaging/daemon.entitlements "$(/usr/libexec/PlistBuddy -c "Print $key" packaging/daemon.entitlements 2>/dev/null || true)" \
        chronicle-daemon/crates/ipc/src/data_root.rs "$(sed -nE 's/^pub const APP_GROUP_ID: &str = "([^"]+)";$/\1/p' chronicle-daemon/crates/ipc/src/data_root.rs)" \
        chronicle-ui/Sources/ChronicleUI/DataRoot.swift "$(sed -nE 's/^ +static let appGroupID = "([^"]+)"$/\1/p' chronicle-ui/Sources/ChronicleUI/DataRoot.swift)" \
        chronicle-daemon/scripts/fetch-whisper-model.sh "$(sed -nE 's/^APP_GROUP_ID="([^"]+)"$/\1/p' chronicle-daemon/scripts/fetch-whisper-model.sh)"
}
GROUP_COPIES="$(app_group_id_copies)"
APP_GROUP_ID="$(head -n 1 <<<"$GROUP_COPIES" | cut -d '|' -f 2)"
if [ -z "$APP_GROUP_ID" ] || [ "$(cut -d '|' -f 2 <<<"$GROUP_COPIES" | sort -u | wc -l | tr -d ' ')" != 1 ]; then
    echo "The app group ID is missing or differs between its copies:" >&2
    sed 's/|/: /' <<<"$GROUP_COPIES" >&2
    exit 1
fi
TEAM_ID="${APP_GROUP_ID%%.*}"

# The socket name has a copy on each side, with the same silent failure.
DAEMON_SOCKET="$(sed -nE 's/^const SOCKET_NAME: &str = "([^"]+)";$/\1/p' chronicle-daemon/src/main.rs)"
UI_SOCKET="$(sed -nE 's/^ +static let socketName = "([^"]+)"$/\1/p' chronicle-ui/Sources/ChronicleUI/DataRoot.swift)"
if [ -z "$DAEMON_SOCKET" ] || [ "$DAEMON_SOCKET" != "$UI_SOCKET" ]; then
    echo "The socket name is missing or differs between its copies:" >&2
    echo "chronicle-daemon/src/main.rs: $DAEMON_SOCKET" >&2
    echo "chronicle-ui/Sources/ChronicleUI/DataRoot.swift: $UI_SOCKET" >&2
    exit 1
fi

# Capture leaves ChronicleUI out by bundle id. If the copies differ, the UI's
# audio is recorded and only a log line says so.
UI_PLIST_ID="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' chronicle-ui/Sources/ChronicleUI/Info.plist 2>/dev/null || true)"
DAEMON_UI_ID="$(sed -nE 's/^pub const UI_BUNDLE_ID: &str = "([^"]+)";$/\1/p' chronicle-daemon/crates/capture/src/engine.rs)"
if [ -z "$UI_PLIST_ID" ] || [ "$UI_PLIST_ID" != "$DAEMON_UI_ID" ]; then
    echo "The UI bundle id is missing or differs between its copies:" >&2
    echo "chronicle-ui/Sources/ChronicleUI/Info.plist: $UI_PLIST_ID" >&2
    echo "chronicle-daemon/crates/capture/src/engine.rs: $DAEMON_UI_ID" >&2
    exit 1
fi

resolve_identity() {
    local matches
    matches="$(security find-identity -v -p codesigning | grep '"Developer ID Application: ' | awk '!seen[$2]++' || true)"
    if [ -n "${CHRONICLE_SIGN_IDENTITY:-}" ]; then
        matches="$(grep -F -- "$CHRONICLE_SIGN_IDENTITY" <<<"$matches" || true)"
    fi
    local count
    count="$(grep -c . <<<"$matches" || true)"
    if [ "$count" -ne 1 ]; then
        echo "Found $count matching Developer ID Application identities; expected 1." >&2
        [ -n "$matches" ] && echo "$matches" >&2
        if [ -n "${CHRONICLE_SIGN_IDENTITY:-}" ]; then
            echo "CHRONICLE_SIGN_IDENTITY is set to '$CHRONICLE_SIGN_IDENTITY'. Change or unset it. See $GUIDE#certificate" >&2
        else
            echo "Set CHRONICLE_SIGN_IDENTITY, or see $GUIDE#certificate" >&2
        fi
        exit 1
    fi
    awk '{print $2}' <<<"$matches"
}

shell_quote() {
    printf "'%s'" "$(printf '%s' "$1" | sed "s/'/'\\\\''/g")"
}

notary_field() {
    /usr/bin/python3 -c 'import json, sys
try:
    print(json.load(sys.stdin).get(sys.argv[1], ""))
except (ValueError, AttributeError):
    pass' "$1"
}

IDENTITY="$(resolve_identity)"

if [ "$CONFIG" = "dist" ]; then
    if ! tree_status="$(git status --porcelain --untracked-files=normal)"; then
        echo "dist could not check the working tree: git status failed." >&2
        exit 1
    fi
    if [ -n "$tree_status" ]; then
        echo "dist needs a clean working tree. Commit or stash your changes first." >&2
        exit 1
    fi
    PROFILE="${CHRONICLE_NOTARY_PROFILE:-chronicle-notary}"
    if ! notary_check="$(xcrun notarytool history --keychain-profile "$PROFILE" 2>&1)"; then
        echo "$notary_check" >&2
        echo "Notary profile '$PROFILE' is not usable. See $GUIDE#notary-profile" >&2
        exit 1
    fi
fi

MANIFEST="chronicle-daemon/Cargo.toml"
CARGO_ARGS=(--manifest-path "$MANIFEST" --message-format=json-render-diagnostics)
SWIFT_ARGS=(-c "$BUILD_CONFIG")
if [ "$CONFIG" = "dist" ]; then
    CARGO_ARGS+=(--locked)
    SWIFT_ARGS+=(--only-use-versions-from-resolved-file)
fi
if [ "$ASSISTANTS" = 1 ] && [ "$CONFIG" = "release" ]; then
    SWIFT_ARGS+=(-Xswiftc -DCHRONICLE_ASSISTANTS)
fi
METADATA="$(cargo metadata --no-deps --format-version 1 --manifest-path "$MANIFEST")"
VERSION="$(/usr/bin/python3 -c 'import json, sys
m = json.load(sys.stdin)
print(next(p["version"] for p in m["packages"] if p["name"] == "chronicle-daemon"))' <<<"$METADATA")"
BUILD="$(git rev-list --count HEAD)"

echo "Building chronicle-daemon and chronicle-mcp ($BUILD_CONFIG)..."
if [ "$BUILD_CONFIG" = "release" ]; then
    CARGO_ARGS+=(--release)
fi
CARGO_JSON="$(CHRONICLE_BUILD_NUMBER="$BUILD" CHRONICLE_DAEMON_BUNDLE_ID="$DAEMON_ID" cargo build "${CARGO_ARGS[@]}" -p chronicle-daemon -p chronicle-mcp)"
DAEMON_BIN="$(/usr/bin/python3 -c 'import json, sys
for line in sys.stdin:
    m = json.loads(line)
    if m.get("reason") == "compiler-artifact" and m["target"]["name"] == "chronicle-daemon" and m.get("executable"):
        print(m["executable"])' <<<"$CARGO_JSON")"
MCP_BIN="$(/usr/bin/python3 -c 'import json, sys
for line in sys.stdin:
    m = json.loads(line)
    if m.get("reason") == "compiler-artifact" and m["target"]["name"] == "chronicle-mcp" and m.get("executable"):
        print(m["executable"])' <<<"$CARGO_JSON")"
# Run by hand, this copy would share the installed app's Vision model cache
# (CHR-238). The next cargo build of this profile puts a development one back.
trap 'rm -f "$DAEMON_BIN"' EXIT
NATIVE_RLIBS="$(/usr/bin/python3 -c 'import json, re, sys
for line in sys.stdin:
    m = json.loads(line)
    if m.get("reason") == "compiler-artifact" and m["target"]["name"] in ("whisper_rs_sys", "audiopus_sys"):
        print(*(f for f in m["filenames"] if f.endswith(".rlib")), sep="\n")
    if m.get("reason") != "build-script-executed":
        continue
    crate = re.search(r"[#/](whisper-rs-sys|audiopus_sys)(?:[@#]|$)", m["package_id"])
    if not crate:
        continue
    out = m["out_dir"]
    dirs = [re.sub(r"^(native|crate|dependency|framework|all)=", "", p) for p in m["linked_paths"]]
    if not dirs or not all(d == out or d.startswith(out + "/") for d in dirs):
        sys.exit(crate.group(1) + " linked a library from outside its own build. For audiopus_sys, set OPUS_NO_PKG_CONFIG=1, unset LIBOPUS_LIB_DIR and OPUS_LIB_DIR, then run cargo clean -p audiopus_sys")' <<<"$CARGO_JSON")"

# The linker sets the binary's minos itself, so check the rlibs, which hold the native objects rustc linked.
if [ "$(wc -l <<<"$NATIVE_RLIBS")" -ne 2 ]; then
    echo "Expected the whisper-rs-sys and audiopus_sys rlibs, got: $NATIVE_RLIBS" >&2
    exit 1
fi
while read -r rlib; do
    minos="$(otool -l "$rlib" | grep -A3 LC_BUILD_VERSION | grep minos || true)"
    if [ -z "$minos" ]; then
        echo "No build version found in $rlib" >&2
        exit 1
    fi
    if grep -qv 'minos 27.0$' <<<"$minos"; then
        echo "$rlib has objects built for another macOS. Clear the stale native builds as .cargo/config.toml describes, and check RUSTFLAGS for an outside -L" >&2
        exit 1
    fi
done <<<"$NATIVE_RLIBS"

if [ "$BUILD_CONFIG" = "release" ]; then
    scripts/check-no-fault-hook.sh "$DAEMON_BIN"
fi

echo "Building ChronicleUI ($BUILD_CONFIG)..."
UI_BIN="$(cd chronicle-ui && swift build "${SWIFT_ARGS[@]}" --show-bin-path)/ChronicleUI"
# SwiftPM doesn't always relink when only the -sectcreate Info.plist changes.
rm -f "$UI_BIN"
(cd chronicle-ui && swift build "${SWIFT_ARGS[@]}")

for bin in "$DAEMON_BIN" "$UI_BIN" "$MCP_BIN"; do
    if [ ! -f "$bin" ]; then
        echo "Binary not found at $bin" >&2
        exit 1
    fi
    archs="$(lipo -archs "$bin")"
    if [ "$archs" != "arm64" ]; then
        echo "$bin is built for '$archs'; expected arm64 only" >&2
        exit 1
    fi
    minos="$(otool -l "$bin" | grep -A3 LC_BUILD_VERSION | grep -m1 minos || true)"
    if [[ "$minos" != *"minos 27.0" ]]; then
        echo "$bin declares '$minos'; expected minos 27.0" >&2
        exit 1
    fi
done

disasm="$(otool -tv "$DAEMON_BIN")"
smmla="$(grep -c smmla <<<"$disasm" || true)"
if [ "$smmla" != "0" ]; then
    echo "$DAEMON_BIN has $smmla i8mm instructions; clear the stale native builds as .cargo/config.toml describes" >&2
    exit 1
fi

daemon_mic="$(launchctl plist __TEXT,__info_plist "$DAEMON_BIN" | /usr/bin/python3 -c 'import re, sys
print(re.search(r"\"NSMicrophoneUsageDescription\" = \"(.*)\";", sys.stdin.read()).group(1))')"
ui_mic="$(/usr/libexec/PlistBuddy -c 'Print :NSMicrophoneUsageDescription' chronicle-ui/Sources/ChronicleUI/Info.plist)"
if [ "$daemon_mic" != "$ui_mic" ]; then
    echo "NSMicrophoneUsageDescription differs between chronicle-daemon/build.rs and the UI Info.plist" >&2
    exit 1
fi

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"; rm -f "$DAEMON_BIN"' EXIT

STAGE="$WORK/app/Chronicle.app"
CONTENTS="$STAGE/Contents"
AGENT_PLIST="$DAEMON_ID.plist"

echo "Assembling Chronicle.app..."
mkdir -p "$CONTENTS/MacOS" "$CONTENTS/Library/LaunchAgents"
cp chronicle-ui/Sources/ChronicleUI/Info.plist "$CONTENTS/Info.plist"
cp "$UI_BIN" "$CONTENTS/MacOS/ChronicleUI"
cp "$DAEMON_BIN" "$CONTENTS/MacOS/chronicle-daemon"
cp "$MCP_BIN" "$CONTENTS/MacOS/chronicle-mcp"
cp "packaging/$AGENT_PLIST" "$CONTENTS/Library/LaunchAgents/$AGENT_PLIST"
printf 'APPL????' > "$CONTENTS/PkgInfo"

/usr/libexec/PlistBuddy \
    -c "Add :CFBundleShortVersionString string $VERSION" \
    -c "Add :CFBundleVersion string $BUILD" \
    "$CONTENTS/Info.plist"
plutil -lint "$CONTENTS/Info.plist" "$CONTENTS/Library/LaunchAgents/$AGENT_PLIST"
[ "$(plutil -extract EnvironmentVariables.CHRONICLE_LOG_BACKEND raw "$CONTENTS/Library/LaunchAgents/$AGENT_PLIST" 2>/dev/null)" = oslog ] \
    || { echo "agent plist must set CHRONICLE_LOG_BACKEND=oslog" >&2; exit 1; }
[ "$(plutil -extract ExitTimeOut raw "$CONTENTS/Library/LaunchAgents/$AGENT_PLIST" 2>/dev/null)" = 30 ] \
    || { echo "agent plist must set ExitTimeOut=30" >&2; exit 1; }
[ "$(plutil -extract ProcessType raw "$CONTENTS/Library/LaunchAgents/$AGENT_PLIST" 2>/dev/null)" = Interactive ] \
    || { echo "agent plist must set ProcessType=Interactive" >&2; exit 1; }

DAEMON_ENT="packaging/daemon.entitlements"
UI_ENT="packaging/ui.entitlements"
MCP_ENT_ARGS=()
TIMESTAMP_ARGS=(--timestamp)
if [ "$CONFIG" = "debug" ]; then
    TIMESTAMP_ARGS=(--timestamp=none)
    cp "$DAEMON_ENT" "$WORK/daemon.entitlements"
    cp "$UI_ENT" "$WORK/ui.entitlements"
    DAEMON_ENT="$WORK/daemon.entitlements"
    UI_ENT="$WORK/ui.entitlements"
    for ent in "$DAEMON_ENT" "$UI_ENT"; do
        /usr/libexec/PlistBuddy -c "Add :com.apple.security.get-task-allow bool true" "$ent"
    done
    /usr/libexec/PlistBuddy -c "Add :com.apple.security.get-task-allow bool true" "$WORK/mcp.entitlements" >/dev/null
    MCP_ENT_ARGS=(--entitlements "$WORK/mcp.entitlements")
fi

sign() {
    codesign --force --sign "$IDENTITY" --options runtime "${TIMESTAMP_ARGS[@]}" "$@"
}

echo "Signing Chronicle.app..."
sign --identifier "$DAEMON_ID" --entitlements "$DAEMON_ENT" "$CONTENTS/MacOS/chronicle-daemon"
sign --identifier "$MCP_ID" ${MCP_ENT_ARGS[@]+"${MCP_ENT_ARGS[@]}"} "$CONTENTS/MacOS/chronicle-mcp"
sign --entitlements "$UI_ENT" "$STAGE"
codesign --verify --strict --deep --verbose=2 "$STAGE"

embedded_id="$(launchctl plist __TEXT,__info_plist "$CONTENTS/MacOS/chronicle-daemon" | sed -nE 's/^[[:space:]]*"CFBundleIdentifier" = "(.*)";$/\1/p')"
if [ "$embedded_id" != "$DAEMON_ID" ]; then
    echo "The bundled daemon embeds the identifier '$embedded_id'; expected $DAEMON_ID" >&2
    exit 1
fi

for code in "$CONTENTS/MacOS/chronicle-daemon" "$STAGE"; do
    name="${code#"$WORK/app/"}"
    if ! info="$(codesign -dvv "$code" 2>&1)"; then
        echo "Could not read the signature of $name: $info" >&2
        exit 1
    fi
    if ! grep -q '^Authority=Developer ID Application: ' <<<"$info"; then
        echo "$name is not signed by a Developer ID Application identity" >&2
        exit 1
    fi
    team="$(sed -n 's/^TeamIdentifier=//p' <<<"$info")"
    if [ "$team" != "$TEAM_ID" ]; then
        echo "$name is signed by team '$team', but the app group $APP_GROUP_ID needs team $TEAM_ID. Check CHRONICLE_SIGN_IDENTITY." >&2
        exit 1
    fi
    if ! ents="$(codesign -d --entitlements - --xml "$code" 2>/dev/null)"; then
        echo "Could not read the entitlements of $name" >&2
        exit 1
    fi
    if [ "$CONFIG" != "debug" ] && grep -q 'com.apple.security.get-task-allow' <<<"$ents"; then
        echo "$name carries get-task-allow in a $CONFIG build" >&2
        exit 1
    fi
    if ! ent_problem="$(APP_GROUP_ID="$APP_GROUP_ID" /usr/bin/python3 -c 'import os, plistlib, sys
data = sys.stdin.buffer.read()
ents = plistlib.loads(data) if data.strip() else {}
group = os.environ["APP_GROUP_ID"]
if ents.get("com.apple.security.application-groups") != [group]:
    print("does not carry exactly the app group " + group)
elif "com.apple.security.app-sandbox" in ents:
    print("carries com.apple.security.app-sandbox")
elif ents.get("com.apple.security.device.audio-input") is not True:
    print("does not carry com.apple.security.device.audio-input")' <<<"$ents")"; then
        echo "Could not parse the entitlements of $name" >&2
        exit 1
    fi
    if [ -n "$ent_problem" ]; then
        echo "$name $ent_problem" >&2
        exit 1
    fi
done

mcp="$CONTENTS/MacOS/chronicle-mcp"
if ! info="$(codesign -dvv "$mcp" 2>&1)"; then
    echo "Could not read the signature of MacOS/chronicle-mcp: $info" >&2
    exit 1
fi
if ! grep -q '^Authority=Developer ID Application: ' <<<"$info"; then
    echo "MacOS/chronicle-mcp is not signed by a Developer ID Application identity" >&2
    exit 1
fi
if [ "$(sed -n 's/^TeamIdentifier=//p' <<<"$info")" != "$TEAM_ID" ]; then
    echo "MacOS/chronicle-mcp is not signed by team $TEAM_ID" >&2
    exit 1
fi
if [ "$(sed -n 's/^Identifier=//p' <<<"$info")" != "$MCP_ID" ]; then
    echo "MacOS/chronicle-mcp is not signed as $MCP_ID" >&2
    exit 1
fi
if ! grep -q 'flags=.*runtime' <<<"$info"; then
    echo "MacOS/chronicle-mcp is not signed with the hardened runtime" >&2
    exit 1
fi
if ! ents="$(codesign -d --entitlements - --xml "$mcp" 2>/dev/null)"; then
    echo "Could not read the entitlements of MacOS/chronicle-mcp" >&2
    exit 1
fi
if ! mcp_problem="$(CONFIG="$CONFIG" /usr/bin/python3 -c 'import os, plistlib, sys
data = sys.stdin.buffer.read()
ents = plistlib.loads(data) if data.strip() else {}
allowed = {"com.apple.security.get-task-allow"} if os.environ["CONFIG"] == "debug" else set()
extra = sorted(set(ents) - allowed)
if extra:
    print("carries entitlements it must not: " + ", ".join(extra))' <<<"$ents")"; then
    echo "Could not parse the entitlements of MacOS/chronicle-mcp" >&2
    exit 1
fi
if [ -n "$mcp_problem" ]; then
    echo "MacOS/chronicle-mcp $mcp_problem" >&2
    exit 1
fi

mkdir -p dist
NEW="dist/.Chronicle.app.new"
rm -rf "$NEW" "$PREVIOUS"
ditto "$STAGE" "$NEW"
codesign --verify --strict --deep "$NEW"
if [ -e "$APP" ]; then
    mv "$APP" "$PREVIOUS"
fi
if ! mv "$NEW" "$APP"; then
    if [ -e "$PREVIOUS" ]; then
        mv "$PREVIOUS" "$APP"
        echo "Could not move the new bundle into $APP. The previous bundle is back in place." >&2
    else
        echo "Could not move the new bundle into $APP." >&2
    fi
    exit 1
fi
rm -rf "$PREVIOUS"

if [ "$CONFIG" = "dist" ]; then
    DMG="dist/Chronicle-$VERSION.dmg"
    PENDING="dist/Chronicle-$VERSION.pending.dmg"
    NOTARY_TIMEOUT_MIN=30
    Q_PENDING="$(shell_quote "$PWD/$PENDING")"
    Q_DMG="$(shell_quote "$PWD/$DMG")"
    Q_PROFILE="$(shell_quote "$PROFILE")"
    FINISH_CMD="xcrun stapler staple $Q_PENDING && xcrun stapler validate $Q_PENDING && spctl --assess --type open --context context:primary-signature $Q_PENDING && spctl --assess --type open --context context:primary-signature -v $Q_PENDING 2>&1 | grep -qx 'source=Notarized Developer ID' && mv -f $Q_PENDING $Q_DMG"
    echo "Packaging $PENDING..."
    mkdir "$WORK/dmg"
    ditto "$APP" "$WORK/dmg/Chronicle.app"
    ln -s /Applications "$WORK/dmg/Applications"
    hdiutil create -volname Chronicle -srcfolder "$WORK/dmg" -fs HFS+ -format UDZO -ov "$PENDING"
    codesign --sign "$IDENTITY" --timestamp "$PENDING"

    echo "Notarizing $PENDING. This usually takes a few minutes..."
    notary_rc=0
    NOTARY_JSON="$(xcrun notarytool submit "$PENDING" --keychain-profile "$PROFILE" --wait --timeout "${NOTARY_TIMEOUT_MIN}m" --output-format json 2>"$WORK/notary.err")" || notary_rc=$?
    if [ -n "$NOTARY_JSON" ]; then
        cat "$WORK/notary.err" >&2
    else
        NOTARY_JSON="$(cat "$WORK/notary.err")"
    fi
    NOTARY_ID="$(notary_field id <<<"$NOTARY_JSON")"
    NOTARY_STATUS="$(notary_field status <<<"$NOTARY_JSON")"
    if [ "$notary_rc" -ne 0 ] && [ "$NOTARY_STATUS" = "Accepted" ]; then
        NOTARY_STATUS=""
    fi
    # On timeout, notarytool exits 124 and prints JSON with no status to stderr.
    if [ "$notary_rc" -eq 124 ] && [ -z "$NOTARY_STATUS" ] && [ -n "$NOTARY_ID" ]; then
        NOTARY_STATUS="In Progress"
    fi
    case "$NOTARY_STATUS" in
        Accepted) ;;
        Invalid|Rejected)
            echo "Notarization $NOTARY_STATUS. Submission ID: $NOTARY_ID" >&2
            if ! xcrun notarytool log "$NOTARY_ID" --keychain-profile "$PROFILE" >&2; then
                echo "Warning: could not fetch the notary log. Retry with: xcrun notarytool log $NOTARY_ID --keychain-profile $Q_PROFILE" >&2
            fi
            echo "See $GUIDE#troubleshooting" >&2
            exit 1
            ;;
        "In Progress")
            echo "Notarization did not finish within $NOTARY_TIMEOUT_MIN minutes. Submission ID: $NOTARY_ID" >&2
            echo "Apple keeps processing it. Run this as one line to finish:" >&2
            echo "  xcrun notarytool wait $NOTARY_ID --keychain-profile $Q_PROFILE && $FINISH_CMD" >&2
            exit 1
            ;;
        *)
            echo "notarytool submit failed or printed no usable result:" >&2
            if [ -n "$NOTARY_JSON" ]; then
                echo "$NOTARY_JSON" >&2
            fi
            if [ -n "$NOTARY_ID" ]; then
                echo "Submission ID: $NOTARY_ID" >&2
                echo "Check it with: xcrun notarytool info $NOTARY_ID --keychain-profile $Q_PROFILE" >&2
            else
                echo "Check recent submissions with: xcrun notarytool history --keychain-profile $Q_PROFILE" >&2
            fi
            exit 1
            ;;
    esac

    if ! xcrun stapler staple "$PENDING" || ! xcrun stapler validate "$PENDING"; then
        echo "Notarized, but stapling failed. Retry this as one line:" >&2
        echo "  $FINISH_CMD" >&2
        exit 1
    fi
    if ! assess="$(spctl --assess --type open --context context:primary-signature -v "$PENDING" 2>&1)" \
        || ! grep -qx 'source=Notarized Developer ID' <<<"$assess"; then
        echo "$assess" >&2
        echo "Gatekeeper did not accept $PENDING as notarized. See $GUIDE#troubleshooting" >&2
        exit 1
    fi
    echo "$assess"
    mv -f "$PENDING" "$DMG"
fi

echo ""
echo "Built: $APP (version $VERSION, build $BUILD)"
if [ "$CONFIG" = "dist" ]; then
    echo "Notarized: $DMG"
fi
echo "Launch with: open $(shell_quote "$PWD/$APP")"
