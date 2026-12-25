#!/usr/bin/env bash
# Developer ID signing, notarisation and the checks of NeoDesk's macOS
# builds. Runs on the macOS runners of flutter-build.yml and the release
# workflows, with the system's bash 3.2.
#
#   macos_codesign.sh keychain
#       Imports the certificate (MACOS_P12_BASE64, MACOS_P12_PASSWORD) into
#       a keychain of its own and checks that MACOS_CODESIGN_IDENTITY names
#       a Developer ID Application identity in it, of NeoDesk's team.
#   macos_codesign.sh sign-app <app> <entitlements>
#       Signs every Mach-O file and nested bundle from the inside out, then
#       the app with the entitlements, all with the hardened runtime and a
#       secure timestamp.
#   macos_codesign.sh sign-dmg <dmg>
#   macos_codesign.sh notarize <app|dmg>
#       Sends it to Apple's notary service (MACOS_NOTARIZE_JSON, the App
#       Store Connect API key as rcodesign's JSON, raw or in base64), waits
#       up to NOTARY_MAX_WAIT seconds and staples the ticket. An upload to
#       Apple's storage that fails is sent again as a new submission, up to
#       NOTARY_UPLOADS times, NOTARY_RETRY_SLEEP seconds apart and longer
#       each time. A rejection prints Apple's log.
#   macos_codesign.sh verify <file>...
#       Checks a .app, .dmg, .zip or .tar.gz (the apps inside the last two):
#       signatures, team, hardened runtime, entitlements, Gatekeeper's
#       verdict "Notarized Developer ID" and the stapled ticket.
#   macos_codesign.sh cleanup
#
# Nothing here prints a secret: the certificate and the API key go from the
# environment into files under RUNNER_TEMP, which cleanup removes, and the
# key's ids are masked in the log.

set -euo pipefail

# The team of NeoDesk's Developer ID certificate. Builds of the
# neodesk-client repository must carry it: macOS ties the privacy
# permissions to it, so a build of another team would ask for them again.
# The repository goes by its id, which stays when it is renamed or moved.
# EXPECTED_TEAM_ID overrides it; other repositories take the team of their
# own certificate.
NEODESK_TEAM_ID="8ZANF9LQ39"
NEODESK_REPOSITORY_ID="1468068851"

TMP="${RUNNER_TEMP:-${TMPDIR:-/tmp}}"
KEYCHAIN="${TMP}/neodesk-signing.keychain-db"
NOTARY_KEY_FILE="${TMP}/neodesk-notary-key.json"
NOTARY_MAX_WAIT="${NOTARY_MAX_WAIT:-3600}"
NOTARY_UPLOADS="${NOTARY_UPLOADS:-3}"
NOTARY_RETRY_SLEEP="${NOTARY_RETRY_SLEEP:-30}"
ENTITLEMENTS_DEFAULT="$(cd "$(dirname "$0")/.." && pwd)/flutter/macos/Runner/Release.entitlements"

fail() {
  echo "::error::$*" >&2
  exit 1
}

expected_team() {
  if [ -n "${EXPECTED_TEAM_ID:-}" ]; then
    echo "${EXPECTED_TEAM_ID}"
  elif [ "${GITHUB_REPOSITORY_ID:-}" = "${NEODESK_REPOSITORY_ID}" ]; then
    echo "${NEODESK_TEAM_ID}"
  fi
}

is_macho() {
  case "$(file -b "$1")" in
    *Mach-O*) return 0 ;;
  esac
  return 1
}

# Every file under $1, the deepest first.
files_deepest_first() {
  find "$1" -type f | awk -F/ '{ print NF "\t" $0 }' | sort -rn | cut -f2-
}

keychain() {
  : "${MACOS_P12_BASE64:?}" "${MACOS_P12_PASSWORD:?}" "${MACOS_CODESIGN_IDENTITY:?}"
  local p12 pass identities line team expected
  p12="$(mktemp "${TMP}/cert.XXXXXX")"
  printf '%s' "${MACOS_P12_BASE64}" | base64 --decode > "${p12}"
  pass="$(uuidgen)"
  echo "::add-mask::${pass}"
  rm -f "${KEYCHAIN}"
  security create-keychain -p "${pass}" "${KEYCHAIN}"
  security set-keychain-settings -lut 21600 "${KEYCHAIN}"
  security unlock-keychain -p "${pass}" "${KEYCHAIN}"
  if ! security import "${p12}" -k "${KEYCHAIN}" -f pkcs12 -P "${MACOS_P12_PASSWORD}" \
    -T /usr/bin/codesign -T /usr/bin/security >/dev/null; then
    rm -f "${p12}"
    fail "MACOS_P12_BASE64 could not be imported with MACOS_P12_PASSWORD"
  fi
  rm -f "${p12}"
  security set-key-partition-list -S apple-tool:,apple: -s -k "${pass}" "${KEYCHAIN}" >/dev/null
  # shellcheck disable=SC2046
  security list-keychains -d user -s "${KEYCHAIN}" $(security list-keychains -d user | tr -d '"')

  # The identities' names are public: every signed file carries them.
  identities="$(security find-identity -v -p codesigning "${KEYCHAIN}")"
  echo "${identities}"
  line="$(grep -iF -- "${MACOS_CODESIGN_IDENTITY}" <<<"${identities}" | head -n 1 || true)"
  if [ -z "${line}" ]; then
    fail "MACOS_CODESIGN_IDENTITY names no valid signing identity of the imported certificate"
  fi
  case "${line}" in
    *'"Developer ID Application: '*) ;;
    *) fail "MACOS_CODESIGN_IDENTITY is not a Developer ID Application identity: ${line}" ;;
  esac
  team="$(sed -n 's/.*(\([A-Z0-9]\{10\}\))".*/\1/p' <<<"${line}")"
  [ -n "${team}" ] || fail "No team ID in the identity: ${line}"
  expected="$(expected_team)"
  if [ -n "${expected}" ] && [ "${team}" != "${expected}" ]; then
    fail "The certificate is of team ${team}, NeoDesk's builds are signed by team ${expected}"
  fi
  echo "Signing as team ${team}"
  if [ -n "${GITHUB_ENV:-}" ]; then
    echo "SIGNING_TEAM_ID=${team}" >> "${GITHUB_ENV}"
  fi
}

# codesign with the identity, retried: the timestamp server sometimes fails.
sign() {
  local attempt
  for attempt in 1 2 3; do
    if codesign --force --timestamp --keychain "${KEYCHAIN}" -s "${MACOS_CODESIGN_IDENTITY}" "$@"; then
      return 0
    fi
    echo "codesign failed (attempt ${attempt}), trying again" >&2
    sleep $((attempt * 15))
  done
  fail "codesign failed for ${*: -1}"
}

sign_app() {
  local app="${1:?app}" entitlements="${2:-${ENTITLEMENTS_DEFAULT}}" info bundle_id main f b
  : "${MACOS_CODESIGN_IDENTITY:?}"
  app="${app%/}"
  info="${app}/Contents/Info.plist"
  [ -f "${info}" ] || fail "${app} is not an app bundle"
  [ -f "${entitlements}" ] || fail "No entitlements file ${entitlements}"
  bundle_id="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "${info}")"
  main="${app}/Contents/MacOS/$(/usr/libexec/PlistBuddy -c 'Print :CFBundleExecutable' "${info}")"

  # Loose Mach-O files, deepest first: the Rust library, the frameworks'
  # binaries and the helpers next to the app's executable (the service the
  # LaunchDaemon runs), which get identifiers under the app's.
  while IFS= read -r f; do
    [ "${f}" != "${main}" ] || continue
    is_macho "${f}" || continue
    case "${f}" in
      "${app}/Contents/MacOS/"*)
        sign --options runtime --identifier "${bundle_id}.$(basename "${f}")" "${f}"
        ;;
      *)
        sign --options runtime "${f}"
        ;;
    esac
  done < <(files_deepest_first "${app}")

  # Nested bundles, deepest first: the frameworks, and the plugins'
  # privacy bundles, which Xcode signs ad hoc although they hold no code.
  while IFS= read -r b; do
    case "${b}" in
      *.framework | *.app | *.xpc | *.appex) ;;
      *) [ -f "${b}/Contents/Info.plist" ] || continue ;;
    esac
    sign --options runtime "${b}"
  done < <(find "${app}/Contents" -depth -type d \( -name '*.framework' -o -name '*.app' \
    -o -name '*.xpc' -o -name '*.appex' -o -name '*.bundle' -o -name '*.plugin' \))

  # The app last, with its entitlements: a plain --force would drop the
  # ones Xcode set, and Xcode's carry get-task-allow, which Apple refuses.
  sign --options runtime --entitlements "${entitlements}" "${app}"
  codesign --verify --deep --strict --verbose=2 "${app}"
}

sign_dmg() {
  local dmg="${1:?dmg}"
  : "${MACOS_CODESIGN_IDENTITY:?}"
  sign "${dmg}"
  codesign --verify --strict --verbose=2 "${dmg}"
}

write_notary_key() {
  [ -s "${NOTARY_KEY_FILE}" ] && return 0
  : "${MACOS_NOTARIZE_JSON:?}"
  (umask 077 && python3 - "${NOTARY_KEY_FILE}" <<'PY'
import base64, binascii, json, os, sys

raw = os.environ["MACOS_NOTARIZE_JSON"].strip()
try:
    key = json.loads(raw)
except ValueError:
    try:
        key = json.loads(base64.b64decode(raw, validate=False))
    except (ValueError, binascii.Error):
        sys.exit("::error::MACOS_NOTARIZE_JSON is neither rcodesign's API key JSON nor that in base64")
missing = [k for k in ("issuer_id", "key_id", "private_key") if not key.get(k)]
if missing:
    sys.exit("::error::MACOS_NOTARIZE_JSON lacks " + ", ".join(missing))
# Masked in case a tool logs them; the runner hides these lines.
for value in (key["issuer_id"], key["key_id"]):
    print("::add-mask::" + value)
for line in key["private_key"].splitlines():
    if len(line.strip()) > 8 and not line.startswith("-----"):
        print("::add-mask::" + line.strip())
with open(sys.argv[1], "w", encoding="utf-8") as fh:
    json.dump(key, fh)
PY
  )
}

notarize() {
  local path="${1:?path}" log id status=0 attempt start left upload
  path="${path%/}"
  command -v rcodesign >/dev/null || fail "rcodesign is not installed"
  write_notary_key
  log="$(mktemp "${TMP}/notary.XXXXXX")"
  start="$(date +%s)"
  # rcodesign creates the submission, then uploads the file to Apple's S3
  # storage. When that upload fails (a connect timeout from the runner),
  # Apple has nothing to check and the submission never ends: send the
  # file again as a new submission.
  upload=1
  while :; do
    echo "Sending $(basename "${path}") to Apple's notary service (waiting up to ${NOTARY_MAX_WAIT} s)"
    status=0
    rcodesign notary-submit --api-key-file "${NOTARY_KEY_FILE}" --wait \
      --max-wait-seconds "${NOTARY_MAX_WAIT}" "${path}" 2>&1 | tee "${log}" || status=$?
    id="$(sed -n 's/.*submission ID: \([0-9a-fA-F-]\{36\}\).*/\1/p' "${log}" | head -n 1)"
    if [ "${status}" -eq 0 ] || ! grep -q 's3 upload error' "${log}"; then
      break
    fi
    if [ "${upload}" -ge "${NOTARY_UPLOADS}" ]; then
      fail "Uploading $(basename "${path}") to Apple's notary service failed ${upload} times (last submission ${id:-none}); Apple got no file to check"
    fi
    echo "The upload of submission ${id:-none} failed; sending $(basename "${path}") again in $((upload * NOTARY_RETRY_SLEEP)) s (upload ${upload} of ${NOTARY_UPLOADS})"
    sleep $((upload * NOTARY_RETRY_SLEEP))
    upload=$((upload + 1))
  done
  # A network error while polling ends rcodesign although Apple goes on
  # with the submission: wait on it again, up to the same limit in all.
  for attempt in 1 2 3 4 5; do
    if [ "${status}" -eq 0 ] || [ -z "${id}" ] || ! grep -q 'error sending request' "${log}"; then
      break
    fi
    left=$((NOTARY_MAX_WAIT - ($(date +%s) - start)))
    [ "${left}" -gt 0 ] || break
    echo "Polling Apple failed, waiting on submission ${id} again (attempt ${attempt})"
    sleep 20
    status=0
    rcodesign notary-wait --api-key-file "${NOTARY_KEY_FILE}" --max-wait-seconds "${left}" "${id}" 2>&1 |
      tee "${log}" || status=$?
  done
  if [ "${status}" -ne 0 ]; then
    if [ -n "${id}" ]; then
      echo "Apple's log of submission ${id}:"
      rcodesign notary-log --api-key-file "${NOTARY_KEY_FILE}" "${id}" || true
      if grep -qiE 'invalid|rejected' "${log}"; then
        fail "Apple rejected $(basename "${path}") (submission ${id}); its log is above"
      fi
      fail "Notarising $(basename "${path}") did not finish within ${NOTARY_MAX_WAIT} s or failed (submission ${id}); Apple's log, if there is one yet, is above"
    fi
    fail "Uploading $(basename "${path}") to Apple's notary service failed"
  fi
  rm -f "${log}"

  # The ticket can take a moment to reach the servers stapler asks.
  for attempt in 1 2 3 4 5 6; do
    if xcrun stapler staple "${path}"; then
      xcrun stapler validate "${path}"
      return 0
    fi
    echo "stapling failed (attempt ${attempt}), trying again in $((attempt * 20)) s" >&2
    sleep $((attempt * 20))
  done
  fail "Could not staple the ticket to $(basename "${path}") (submission ${id})"
}

# Gatekeeper's verdict needs assessments on, which a runner may have off.
ensure_gatekeeper() {
  if [[ "$(spctl --status 2>&1)" == *"assessments enabled"* ]]; then
    return 0
  fi
  echo "Gatekeeper is off on this runner, turning it on for the checks"
  sudo spctl --global-enable 2>/dev/null || sudo spctl --master-enable 2>/dev/null || true
  [[ "$(spctl --status 2>&1)" == *"assessments enabled"* ]] ||
    fail "Gatekeeper assessments are off on this runner and could not be turned on"
}

# Checks one signature's details (codesign -dvv) against the team.
check_details() { # what, details, team
  local what="$1" details="$2" team="$3" got
  got="$(sed -n 's/^TeamIdentifier=//p' <<<"${details}")"
  [ "${got}" = "${team}" ] || fail "${what}: team ${got:-none}, expected ${team}"
  grep -q '^Authority=Developer ID Application: ' <<<"${details}" ||
    fail "${what}: not signed with a Developer ID Application certificate"
  grep -q '^Timestamp=' <<<"${details}" || fail "${what}: no secure timestamp"
}

verify_app() { # app, [team]
  local app="${1%/}" team="${2:-}" details f n=0 entitlements expected_entitlements verdict
  echo "== $(basename "${app}")"
  codesign --verify --deep --strict --verbose=2 "${app}" || fail "${app}: the signature does not verify"
  details="$(codesign -dvv "${app}" 2>&1)"
  if [ -z "${team}" ]; then
    team="$(sed -n 's/^TeamIdentifier=//p' <<<"${details}")"
  fi
  check_details "$(basename "${app}")" "${details}" "${team}"
  grep -q '^CodeDirectory.*flags=.*runtime' <<<"${details}" || fail "${app}: no hardened runtime"
  grep -E '^(Identifier|Authority|TeamIdentifier|Timestamp)=' <<<"${details}" || true

  while IFS= read -r f; do
    is_macho "${f}" || continue
    n=$((n + 1))
    details="$(codesign -dvv "${f}" 2>&1)" || fail "${f#"${app}/"}: not signed"
    check_details "${f#"${app}/"}" "${details}" "${team}"
    grep -q '^CodeDirectory.*flags=.*runtime' <<<"${details}" ||
      fail "${f#"${app}/"}: no hardened runtime"
  done < <(files_deepest_first "${app}")
  echo "${n} Mach-O files signed by team ${team} with the hardened runtime"

  # Nested bundles with a signature of their own (frameworks, the privacy
  # bundles): none may keep another one, such as Xcode's ad-hoc signature.
  n=0
  while IFS= read -r f; do
    f="$(dirname "${f}")"
    [ "$(basename "${f}")" != Contents ] || f="$(dirname "${f}")"
    [ "${f}" != "${app}" ] || continue
    n=$((n + 1))
    details="$(codesign -dvv "${f}" 2>&1)" || fail "${f#"${app}/"}: not signed"
    check_details "${f#"${app}/"}" "${details}" "${team}"
  done < <(find "${app}/Contents" -type d -name _CodeSignature)
  echo "${n} nested bundles signed by team ${team}"

  entitlements="$(codesign -d --entitlements - --xml "${app}" 2>/dev/null)"
  expected_entitlements="${ENTITLEMENTS:-${ENTITLEMENTS_DEFAULT}}"
  if [ -f "${expected_entitlements}" ]; then
    python3 - "${expected_entitlements}" "${entitlements}" <<'PY' || fail "${app}: entitlements differ from Release.entitlements"
import plistlib, sys
want = plistlib.load(open(sys.argv[1], "rb"))
got = plistlib.loads(sys.argv[2].encode()) if sys.argv[2].strip() else {}
if want != got:
    print("expected:", sorted(want.items()))
    print("signed:  ", sorted(got.items()))
    sys.exit(1)
print("entitlements:", ", ".join(sorted(k for k, v in got.items() if v)))
PY
  fi
  if [[ "${entitlements}" == *get-task-allow* ]]; then
    fail "${app}: carries get-task-allow"
  fi

  verdict="$(spctl -a -t exec -vv "${app}" 2>&1)" || fail "${app}: Gatekeeper rejects it: ${verdict}"
  echo "${verdict}"
  grep -q '^source=Notarized Developer ID' <<<"${verdict}" ||
    fail "${app}: Gatekeeper's source is not Notarized Developer ID"
  xcrun stapler validate "${app}" || fail "${app}: no stapled ticket"
}

# Apps in a folder unpacked from an archive or a dmg, one per line.
apps_in() {
  find "$1" -maxdepth 2 -type d -name '*.app' ! -path '*/*.app/*'
}

verify_apps_in() { # folder, what, team
  local dir="$1" what="$2" team="$3" app n=0
  while IFS= read -r app; do
    n=$((n + 1))
    verify_app "${app}" "${team}"
  done < <(apps_in "${dir}")
  [ "${n}" -gt 0 ] || fail "${what}: no app inside"
}

verify_dmg() { # dmg, team
  local dmg="$1" team="$2" details verdict mnt status=0
  echo "== $(basename "${dmg}")"
  codesign --verify --strict --verbose=2 "${dmg}" || fail "${dmg}: the signature does not verify"
  details="$(codesign -dvv "${dmg}" 2>&1)"
  [ -n "${team}" ] || team="$(sed -n 's/^TeamIdentifier=//p' <<<"${details}")"
  check_details "$(basename "${dmg}")" "${details}" "${team}"
  verdict="$(spctl -a -t open --context context:primary-signature -vv "${dmg}" 2>&1)" ||
    fail "${dmg}: Gatekeeper rejects it: ${verdict}"
  echo "${verdict}"
  grep -q '^source=Notarized Developer ID' <<<"${verdict}" ||
    fail "${dmg}: Gatekeeper's source is not Notarized Developer ID"
  xcrun stapler validate "${dmg}" || fail "${dmg}: no stapled ticket"
  mnt="$(mktemp -d "${TMP}/dmg.XXXXXX")"
  hdiutil attach -nobrowse -readonly -noautoopen -mountpoint "${mnt}" "${dmg}" >/dev/null
  (verify_apps_in "${mnt}" "${dmg}" "${team}") || status=$?
  hdiutil detach "${mnt}" -force >/dev/null || true
  rmdir "${mnt}" 2>/dev/null || true
  [ "${status}" -eq 0 ] || exit "${status}"
}

verify_archive() { # zip or tar.gz, team
  local archive="$1" team="$2" dir
  echo "== $(basename "${archive}")"
  dir="$(mktemp -d "${TMP}/unpack.XXXXXX")"
  case "${archive}" in
    *.zip)
      unzip -Z1 "${archive}" > "${dir}.list"
      if grep -qE '(^|/)(__MACOSX/|\._)' "${dir}.list"; then
        fail "${archive}: holds AppleDouble files, which break the app's seal on other unpackers"
      fi
      ditto -x -k "${archive}" "${dir}"
      ;;
    *.tar.gz | *.tgz)
      tar -tzf "${archive}" > "${dir}.list"
      if grep -qE '(^|/)\._' "${dir}.list"; then
        fail "${archive}: holds AppleDouble files, which break the app's seal on other unpackers"
      fi
      tar -xzf "${archive}" -C "${dir}"
      ;;
  esac
  verify_apps_in "${dir}" "${archive}" "${team}"
  rm -rf "${dir}" "${dir}.list"
}

verify() {
  [ "$#" -gt 0 ] || fail "verify: no files"
  local team f
  # NeoDesk's team; else the one keychain found; else each file's own.
  team="$(expected_team)"
  [ -n "${team}" ] || team="${SIGNING_TEAM_ID:-}"
  ensure_gatekeeper
  for f in "$@"; do
    [ -e "${f}" ] || fail "${f} does not exist"
    case "${f}" in
      *.app | *.app/) verify_app "${f}" "${team}" ;;
      *.dmg) verify_dmg "${f}" "${team}" ;;
      *.zip | *.tar.gz | *.tgz) verify_archive "${f}" "${team}" ;;
      *) fail "verify: don't know how to check ${f}" ;;
    esac
  done
  echo "All checked: Developer ID signed, notarised and stapled"
}

cleanup() {
  security delete-keychain "${KEYCHAIN}" 2>/dev/null || true
  rm -f "${KEYCHAIN}" "${NOTARY_KEY_FILE}"
}

command="${1:-}"
[ "$#" -gt 0 ] && shift
case "${command}" in
  keychain) keychain ;;
  sign-app) sign_app "$@" ;;
  sign-dmg) sign_dmg "$@" ;;
  notarize) notarize "$@" ;;
  verify) verify "$@" ;;
  cleanup) cleanup ;;
  *)
    sed -n '2,25p' "$0" >&2
    exit 2
    ;;
esac
