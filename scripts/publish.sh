#!/bin/sh
# Uploads one built target to faynoSync and, with FAYNOSYNC_TUF=true, signs it as a TUF target.
# usage: scripts/publish.sh <rust target> <aarch64|x86_64> [release|debug]
set -eu

target=$1
arch=$2
profile=${3:-release}
cli=${FAYNOSYNC_CLI:-faynosync-cli}
: "${FAYNOSYNC_URL:?}" "${FAYNOSYNC_ACCOUNT:?}" "${FAYNOSYNC_APP_NAME:?}" "${FAYNOSYNC_TOKEN:?}"

version=$(sed -n 's/^  "version": "\(.*\)",$/\1/p' src-tauri/tauri.conf.json)
bundle=src-tauri/target/$target/$profile/bundle
tarball=$(ls -t "$bundle"/macos/*.app.tar.gz | head -1)
dmg=$(ls -t "$bundle"/dmg/*_"$version"_*.dmg | head -1)
[ -f "$tarball.sig" ] || { echo "$tarball.sig is missing: build with TAURI_SIGNING_PRIVATE_KEY set"; exit 1; }

set -- upload --app "$FAYNOSYNC_APP_NAME" --version "$version" --channel "${FAYNOSYNC_CHANNEL:-}" \
	--platform darwin --arch "$arch" --updater tauri --signature "$(cat "$tarball.sig")" --publish \
	--file "$tarball" --file "$dmg"
[ -z "${CHANGELOG_FILE:-}" ] || set -- "$@" --changelog-file "$CHANGELOG_FILE"
"$cli" "$@"

[ "${FAYNOSYNC_TUF:-}" = true ] || exit 0

# The token goes to curl on stdin, never on the command line.
api() {
	printf 'header = "Authorization: Bearer %s"\n' "$FAYNOSYNC_TOKEN" | curl -sS -K - "$@"
}
json() {
	python3 -c "import json,sys; d=json.load(sys.stdin); print($1)"
}
base=${FAYNOSYNC_URL%/}

app_id=$(api "$base/app/list" | json "next(a['ID'] for a in d['apps'] if a['AppName'] == __import__('os').environ['FAYNOSYNC_APP_NAME'])")
reply=$(api -w '\n%{http_code}' -H 'Content-Type: application/json' -X POST "$base/tuf/v1/artifacts/publish" \
	-d "{\"app_id\":\"$app_id\",\"version\":\"$version\"}")
code=$(printf '%s\n' "$reply" | tail -1)
body=$(printf '%s\n' "$reply" | sed '$d')
case $code in
200) echo "TUF: nothing to sign, all artifacts of $version are already targets"; exit 0 ;;
202) ;;
403) echo "TUF publish refused (403): faynoSync API tokens are upload-only; signing needs a user JWT with edit rights"; exit 1 ;;
*) echo "TUF publish failed: HTTP $code: $body"; exit 1 ;;
esac

task=$(printf '%s' "$body" | json "d['data']['task_id']")
for _ in $(seq 60); do
	state=$(api "$base/tuf/v1/task?task_id=$task" | json "d['data']['state']")
	case $state in
	SUCCESS) echo "TUF: $version signed"; exit 0 ;;
	PENDING | STARTED | RECEIVED | RUNNING) sleep 2 ;;
	*) echo "TUF publish task $task: $state"; exit 1 ;;
	esac
done
echo "TUF publish task $task did not finish in 2 minutes"
exit 1
