#!/usr/bin/env bash
#
# Build ResearchWiki as a macOS .app bundle, optionally packaged as a DMG and
# signed/notarized for distribution.
#
# Without CODESIGN_IDENTITY the artifacts are ad-hoc signed: they run locally but
# Gatekeeper blocks them once downloaded. With a Developer ID identity and
# notarization credentials the DMG opens with a plain double-click on any Mac.
#
# Prerequisites:
#   - Rust toolchain
#   - cargo-bundle (`cargo install cargo-bundle --locked`)
#
# Usage:
#   ./scripts/build-macos.sh            # build .app in target/release/bundle/osx/
#   ./scripts/build-macos.sh --dmg      # also create ResearchWiki-macos.dmg
#   CODESIGN_IDENTITY="Developer ID Application: Your Name (TEAMID)" \
#       NOTARYTOOL_PROFILE=researchwiki \
#       ./scripts/build-macos.sh --dmg --notarize
#
set -euo pipefail
cd "$(dirname "$0")/.."

APP_NAME="ResearchWiki"
APP_PATH="target/release/bundle/osx/${APP_NAME}.app"
DMG_ROOT="target/release/dmg-root"
DMG_PATH="${APP_NAME}-macos.dmg"

CODESIGN_IDENTITY="${CODESIGN_IDENTITY:-}"
# Unset by default: the bundle is a single statically linked Rust binary, so the
# hardened runtime needs no exemptions. Point this at a plist if notarization ever
# reports a library-validation or JIT problem.
ENTITLEMENTS_FILE="${ENTITLEMENTS_FILE:-}"
NOTARYTOOL_PROFILE="${NOTARYTOOL_PROFILE:-}"
APPLE_ID="${APPLE_ID:-}"
APPLE_TEAM_ID="${APPLE_TEAM_ID:-}"
APPLE_APP_PASSWORD="${APPLE_APP_PASSWORD:-}"
CREATE_DMG=false
NOTARIZE=false

usage() {
    cat <<EOF
Usage: $0 [--dmg] [--notarize]

Options:
  --dmg        Package the .app into ${DMG_PATH} (drag-to-Applications layout).
  --notarize   Submit to Apple's notary service and staple the ticket.
               Requires CODESIGN_IDENTITY plus notarization credentials.
  -h, --help   Show this help.

Environment:
  CODESIGN_IDENTITY    Developer ID Application identity for distribution.
                       Empty (default) means ad-hoc signing.
  ENTITLEMENTS_FILE    Entitlements plist for the outer bundle. Default: none.
  NOTARYTOOL_PROFILE   notarytool keychain profile name (see
                       \`xcrun notarytool store-credentials\`).

Alternative notarization credentials:
  APPLE_ID             Apple ID email.
  APPLE_TEAM_ID        Apple Developer Team ID.
  APPLE_APP_PASSWORD   App-specific password.
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --dmg) CREATE_DMG=true ;;
        --notarize) NOTARIZE=true ;;
        -h|--help) usage; exit 0 ;;
        *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
    esac
    shift
done

if [[ "${NOTARIZE}" == true && -z "${CODESIGN_IDENTITY}" ]]; then
    echo "Notarization requires CODESIGN_IDENTITY with a Developer ID Application certificate." >&2
    exit 2
fi

notarytool_auth_args=()
if [[ -n "${NOTARYTOOL_PROFILE}" ]]; then
    notarytool_auth_args=(--keychain-profile "${NOTARYTOOL_PROFILE}")
elif [[ -n "${APPLE_ID}" || -n "${APPLE_TEAM_ID}" || -n "${APPLE_APP_PASSWORD}" ]]; then
    if [[ -z "${APPLE_ID}" || -z "${APPLE_TEAM_ID}" || -z "${APPLE_APP_PASSWORD}" ]]; then
        echo "APPLE_ID, APPLE_TEAM_ID, and APPLE_APP_PASSWORD must all be set for direct notarization auth." >&2
        exit 2
    fi
    notarytool_auth_args=(--apple-id "${APPLE_ID}" --team-id "${APPLE_TEAM_ID}" --password "${APPLE_APP_PASSWORD}")
fi

if [[ "${NOTARIZE}" == true && ${#notarytool_auth_args[@]} -eq 0 ]]; then
    echo "Notarization requires NOTARYTOOL_PROFILE or APPLE_ID/APPLE_TEAM_ID/APPLE_APP_PASSWORD." >&2
    exit 2
fi

# --options runtime is what makes the signature notarizable; --timestamp attaches a
# secure timestamp so the signature stays valid after the certificate expires.
sign_path() {
    local path="$1"
    local entitlements_file="${2:-}"
    if [[ -n "${CODESIGN_IDENTITY}" ]]; then
        echo "--- Developer ID signing: ${path} ---"
        if [[ -n "${entitlements_file}" ]]; then
            codesign --force --options runtime --timestamp \
                --entitlements "${entitlements_file}" \
                --sign "${CODESIGN_IDENTITY}" \
                "${path}"
        else
            codesign --force --options runtime --timestamp \
                --sign "${CODESIGN_IDENTITY}" \
                "${path}"
        fi
    else
        echo "--- Ad-hoc signing: ${path} ---"
        codesign --force --sign - "${path}"
    fi
    codesign --verify --strict --verbose=2 "${path}"
}

submit_notarization() {
    local path="$1"
    echo "--- Notarizing: ${path} ---"
    xcrun notarytool submit "${path}" "${notarytool_auth_args[@]}" --wait
}

staple_path() {
    local path="$1"
    echo "--- Stapling notarization ticket: ${path} ---"
    xcrun stapler staple "${path}"
    xcrun stapler validate "${path}"
}

# ---------------------------------------------------------------------------
# 1. Bundle
# ---------------------------------------------------------------------------
if ! command -v cargo-bundle &>/dev/null; then
    echo "cargo-bundle not found. Install it with: cargo install cargo-bundle --locked" >&2
    exit 2
fi

echo "--- Building app bundle ---"
cargo bundle --release --bin researchwiki

if [[ ! -d "${APP_PATH}" ]]; then
    echo "Expected bundle at ${APP_PATH} but it does not exist." >&2
    exit 1
fi

# ---------------------------------------------------------------------------
# 2. Sign and notarize the .app
# ---------------------------------------------------------------------------
# The bundle holds a single statically linked Mach-O executable, so signing the
# outer bundle covers everything -- no inside-out walk of nested binaries needed.
sign_path "${APP_PATH}" "${ENTITLEMENTS_FILE}"

if [[ "${NOTARIZE}" == true ]]; then
    APP_ZIP="target/release/${APP_NAME}-macos-app.zip"
    echo "--- Creating notarization ZIP: ${APP_ZIP} ---"
    ditto -c -k --keepParent "${APP_PATH}" "${APP_ZIP}"
    submit_notarization "${APP_ZIP}"
    # Staple the .app itself, not the zip, so the ticket survives into the DMG.
    staple_path "${APP_PATH}"
    spctl --assess --type execute --verbose=4 "${APP_PATH}"
fi

echo "App bundle: ${APP_PATH}"

# ---------------------------------------------------------------------------
# 3. Optionally package a DMG
# ---------------------------------------------------------------------------
if [[ "${CREATE_DMG}" == true ]]; then
    echo "--- Creating DMG: ${DMG_PATH} ---"
    rm -rf "${DMG_ROOT}"
    mkdir -p "${DMG_ROOT}"
    ditto "${APP_PATH}" "${DMG_ROOT}/${APP_NAME}.app"
    ln -s /Applications "${DMG_ROOT}/Applications"
    hdiutil create -volname "${APP_NAME}" \
        -srcfolder "${DMG_ROOT}" -ov -format UDZO \
        "${DMG_PATH}"

    sign_path "${DMG_PATH}"

    if [[ "${NOTARIZE}" == true ]]; then
        submit_notarization "${DMG_PATH}"
        staple_path "${DMG_PATH}"
        # A DMG is assessed as "open", not "execute" -- --type execute always fails here.
        spctl --assess --type open --context context:primary-signature --verbose=4 "${DMG_PATH}"
    fi

    echo "DMG: ${DMG_PATH}"
fi

echo "=== Done ==="
