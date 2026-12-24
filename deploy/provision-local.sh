#!/usr/bin/env bash
# Sets a Pi up on a self-hosted prusa-connect server that fetches its pictures and live view from
# the Pi, so the Pi holds no token. Run with --help for usage.
set -euo pipefail
umask 077

repo=$(cd "$(dirname "$0")/.." && pwd)
readonly repo

usage() {
  cat <<'EOF'
Usage: deploy/provision-local.sh HOST --server URL [options]

Sets up the Pi HOST on a self-hosted prusa-connect server, as an administrator:
  1. runs deploy.sh api and deploy.sh rtsp, so the Pi serves its stills and live video
  2. adds (or updates) a generic camera NAME on the server, on PRINTER if given, that fetches
     both from the Pi's LAN address
  3. waits until the server has fetched a still, and puts the camera's settings back if it can't
  4. removes what an earlier version set up to send stills to the server instead: the output on
     the Pi, and the service account's tokens and role on the server
The Pi needs no token, so there is nothing to renew. Run it again if the Pi's LAN address
changes; keep that address fixed on the router.

Options:
  --server URL       The server as this computer reaches it, for the admin API.
  --camera NAME      The camera's name on the server (default: HOST). Lower-case letters,
                     digits and '-'.
  --printer ID       The device id of the printer the camera watches.
  --id ID            The Pi's old output to remove (default: local).
  --insecure-http    Allow an http:// server, which sends the login unencrypted.
                     For a test server only.
  --ca-file FILE     Trust only the certificate in FILE (PEM) for the server: for a server with
                     a self-signed or private-CA certificate.
  -h, --help

The administrator's login comes from PC_ADMIN_USER and PC_ADMIN_PASSWORD, or is asked for.
PC_ADMIN_SESSION, the token of a session that is already signed in, is used instead when set,
and left signed in.
SSHPASS and PI_SUDO_PASSWORD work as for deploy.sh.
EOF
}

die() {
  printf 'error: %s\n' "$*" >&2
  exit 1
}

step() { printf '  - %s\n' "$*"; }

host=""
server=""
camera=""
printer=""
output_id=local
insecure_http=false
ca_file=""
while (( $# )); do
  case $1 in
    -h | --help) usage; exit 0 ;;
    --server) server=${2:?--server needs a value}; shift ;;
    --camera) camera=${2:?--camera needs a value}; shift ;;
    --printer) printer=${2:?--printer needs a value}; shift ;;
    --id) output_id=${2:?--id needs a value}; shift ;;
    --insecure-http) insecure_http=true ;;
    --ca-file) ca_file=${2:?--ca-file needs a value}; shift ;;
    -*) die "unknown option: $1 (see --help)" ;;
    *) [[ -z $host ]] || die "one host at a time"; host=$1 ;;
  esac
  shift
done
[[ -n $host && -n $server ]] || { usage >&2; exit 2; }
server=${server%/}
camera=${camera:-$host}
[[ $camera =~ ^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$ ]] ||
  die "--camera must be lower-case letters, digits and '-' (a DNS label), e.g. camera-pi-5"
[[ -z $printer || $printer =~ ^[A-Za-z0-9-]+$ ]] || die "--printer is a device id: letters, digits and '-'"
[[ $output_id =~ ^[A-Za-z0-9_-]+$ ]] || die "--id may only contain letters, digits, '-' and '_'"
if [[ $server == http://* ]] && ! $insecure_http; then
  die "$server is http, which sends the login unencrypted; use https, or --insecure-http for a test server"
fi
curl_tls=()
if [[ -n $ca_file ]]; then
  [[ -r $ca_file ]] || die "can't read $ca_file"
  curl_tls=(--cacert "$ca_file")
fi
command -v curl >/dev/null || die "needs curl"
command -v python3 >/dev/null || die "needs python3"

user=${PC_ADMIN_USER:-}
password=${PC_ADMIN_PASSWORD:-}
session=${PC_ADMIN_SESSION:-}
[[ -z $session || $session =~ ^[A-Za-z0-9._~+/=-]+$ ]] || die "PC_ADMIN_SESSION isn't a session token"
if [[ -z $session ]] && [[ -z $user || -z $password ]]; then
  [[ -t 0 ]] || die "set PC_ADMIN_USER and PC_ADMIN_PASSWORD, or run in a terminal"
  [[ -n $user ]] || read -rp "Administrator on $server: " user
  [[ -n $password ]] || { read -rsp "Password for $user: " password; echo; }
fi

work=$(mktemp -d "${XDG_RUNTIME_DIR:-/tmp}/pcc-provision.XXXXXX")
logged_in=false
# curl reads the session's header from this file, so the token isn't on its command line.
: >"$work/session"
if [[ -n $session ]]; then
  printf 'header = "Authorization: Bearer %s"\n' "$session" >"$work/session"
fi
unset session PC_ADMIN_SESSION
cleanup() {
  if $logged_in; then
    curl -sS -m 10 "${curl_tls[@]}" -b "$work/cookies" -X POST "$server/api/v1/auth/logout" \
      -o /dev/null || true
  fi
  rm -rf "$work"
}
trap cleanup EXIT

# Calls the server's API as the administrator: api METHOD PATH [JSON] [HEADER...]. The answer's
# body goes to $work/body, its headers to $work/headers, and its status is printed.
api() {
  local method=$1 path=$2 body=${3:-} args=()
  shift $(( $# < 3 ? $# : 3 ))
  for header in "$@"; do args+=(-H "$header"); done
  if [[ -n $body ]]; then
    printf '%s' "$body" >"$work/request"
    args+=(-H 'Content-Type: application/json' --data-binary "@$work/request")
  fi
  curl -sS -m 30 "${curl_tls[@]}" -K "$work/session" -b "$work/cookies" -c "$work/cookies" \
    -X "$method" "${args[@]}" \
    -D "$work/headers" -o "$work/body" -w '%{http_code}' "$server$path"
}

# Prints the problem document the last call answered, without anything it might echo back.
problem() {
  python3 -I -c '
import json, sys
try:
    d = json.load(open(sys.argv[1]))
    print(" ".join(str(d.get(k, "")) for k in ("code", "title", "detail")).strip())
except Exception:
    print(open(sys.argv[1], errors="replace").read(300).strip())
' "$work/body"
}

echo "==> $host on $server, as camera $camera"

if [[ ! -s $work/session ]]; then
  credentials=$(USER_NAME=$user PASSWORD=$password python3 -I -c '
import json, os
print(json.dumps({"username": os.environ["USER_NAME"], "password": os.environ["PASSWORD"]}))')
  status=$(api POST /api/v1/auth/login "$credentials")
  unset credentials password
  [[ $status == 200 ]] || die "logging in failed (HTTP $status): $(problem)"
  logged_in=true
  step "logged in as $user"
fi

# Sets $settings to the camera's settings on the server, as JSON, or to nothing when it has none.
read_camera() {
  local status
  status=$(api GET /api/v1/camera-settings)
  [[ $status == 200 ]] || die "reading the cameras failed (HTTP $status): $(problem)"
  settings=$(CAMERA=$camera python3 -I -c '
import json, os, sys
items = json.load(open(sys.argv[1]))["items"] or []
mine = [c for c in items if c["name"] == os.environ["CAMERA"]]
print(json.dumps(mine[0]) if mine else "")' "$work/body")
}

# Saves SPEC, a camera's type and config, over the $settings read last. Leaves the server's
# answer in $work.
save_camera() {
  local spec=$1 status precondition="If-None-Match: *"
  if [[ -n $settings ]]; then
    precondition="If-Match: \"$(python3 -I -c '
import json, sys; print(json.loads(sys.argv[1])["version"])' "$settings")\""
  fi
  status=$(api PUT "/api/v1/cameras/$camera" "$spec" "$precondition")
  [[ $status == 200 || $status == 201 ]] || die "saving camera $camera failed (HTTP $status): $(problem)"
}

# Whether the server answers a still taken after SECONDS (Unix time): one it fetched from the Pi
# since then, not one it held from before.
has_still_since() {
  [[ $(api GET "/api/v1/cameras/$camera/snapshot") == 200 ]] && (( $(header_time last-modified) > $1 ))
}

# The time in header NAME of the last answer, in Unix time, or 0 without one.
header_time() {
  python3 -I -c '
import email.utils, sys
time = 0
for line in open(sys.argv[1], errors="replace"):
    name, _, value = line.partition(":")
    if name.strip().lower() == sys.argv[2]:
        time = int(email.utils.parsedate_to_datetime(value.strip()).timestamp())
print(time)' "$work/headers" "$1"
}

# The build is up to date after the first run.
"$repo/deploy/deploy.sh" api "$host" | tee "$work/api" || die "deploy.sh api failed"
"$repo/deploy/deploy.sh" rtsp "$host" --skip-build | tee "$work/rtsp" || die "deploy.sh rtsp failed"
api_url=$(grep -oE 'http://[0-9.]+:[0-9]+/v1' "$work/api" | tail -n 1) || true
stream_url=$(grep -oE 'rtsp://[0-9.]+:[0-9]+/[A-Za-z0-9_-]+' "$work/rtsp" | tail -n 1) || true
[[ -n $api_url && -n $stream_url ]] || die "deploy.sh printed no address for the Pi's API or live video"

read_camera
before=$settings
spec=$(SETTINGS=$settings PRINTER=$printer SNAPSHOT_URL=$api_url/cameras/cam0/still \
  STREAM_URL=$stream_url python3 -I -c '
import json, os
settings = json.loads(os.environ["SETTINGS"] or "{}")
if settings and settings.get("type") != "generic":
    raise SystemExit("the camera exists with type " + settings["type"] + ", not generic")
config = settings.get("config") or {}
config["snapshot_url"] = os.environ["SNAPSHOT_URL"]
config["stream_url"] = os.environ["STREAM_URL"]
if os.environ["PRINTER"]:
    config["printer"] = os.environ["PRINTER"]
print(json.dumps({"type": "generic", "config": config}))') || die "camera $camera can't be changed"
save_camera "$spec"
saved_at=$(header_time date)
step "camera $camera fetches its stills and live view from the Pi${printer:+, on printer $printer}"

# The server keeps a still for 10 s before it fetches the next.
fetched=false
for (( i = 0; i < 15; i++ )); do
  if has_still_since "$saved_at"; then fetched=true; break; fi
  sleep 2
done
if ! $fetched; then
  if [[ -n $before ]]; then
    read_camera
    save_camera "$(python3 -I -c '
import json, sys
settings = json.loads(sys.argv[1])
print(json.dumps({"type": settings["type"], "config": settings["config"]}))' "$before")"
    step "put camera $camera's earlier settings back"
  fi
  die "the server got no still from $api_url. Can it reach that address, and is nobody watching live view?"
fi
step "the server has fetched a still from the Pi"

"$repo/deploy/deploy.sh" remove-local "$host" --id "$output_id" --skip-build ||
  die "deploy.sh remove-local failed; run this again"

# The service account an earlier version made, with its tokens.
subject=service_account:$camera
status=$(api GET "/api/v1/auth/credentials?subject=$subject")
[[ $status == 200 ]] || die "listing $subject's tokens failed (HTTP $status): $(problem)"
NAME="$camera camera (prusa-connect-camera)" python3 -I -c '
import json, os, sys
for c in json.load(open(sys.argv[1]))["items"] or []:
    print("ours" if c["name"] == os.environ["NAME"] else "other", c["id"])' \
  "$work/body" >"$work/tokens"
revoked=0 kept=0
while read -r whose id; do
  if [[ $whose == other ]]; then
    kept=$((kept + 1))
    continue
  fi
  status=$(api DELETE "/api/v1/auth/credentials/$id")
  [[ $status == 204 || $status == 200 ]] || die "revoking token $id failed (HTTP $status): $(problem)"
  revoked=$((revoked + 1))
done <"$work/tokens"
(( revoked > 0 )) && step "revoked $revoked token(s) of $subject, which nothing uses now"
if (( kept > 0 )); then
  step "$subject has $kept other token(s), so it keeps its role on the camera"
else
  status=$(api DELETE "/api/v1/grants/device/$camera?relation=operator&subject=$subject")
  [[ $status == 204 || $status == 200 ]] ||
    die "taking $subject's role away failed (HTTP $status): $(problem)"
fi
echo "==> $host is set up on $server"
