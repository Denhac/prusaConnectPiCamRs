#!/usr/bin/env bash
# Builds prusa-connect-camera for 64-bit Raspberry Pi OS and installs or upgrades it on
# Raspberry Pis over SSH. Run with --help for usage.
set -euo pipefail
umask 077

readonly TARGET=aarch64-unknown-linux-musl
repo=$(cd "$(dirname "$0")/.." && pwd)
readonly repo

usage() {
  cat <<'EOF'
Usage:
  deploy/deploy.sh install HOST [--token-file FILE] [--name NAME] [--fingerprint VALUE] [--live]
  deploy/deploy.sh upgrade HOST...
  deploy/deploy.sh add-local HOST --url URL --server-camera NAME [--id ID]
                             [--token-file FILE | --keep-token] [--ca-file FILE] [--insecure-http]
  deploy/deploy.sh remove-local HOST [--id ID]
  deploy/deploy.sh remove-cloud HOST...
  deploy/deploy.sh rtsp HOST [--listen ADDRESS:PORT]
  deploy/deploy.sh remove-rtsp HOST
  deploy/deploy.sh api HOST [--listen ADDRESS:PORT]
  deploy/deploy.sh remove-api HOST

install  Sets up a Pi with its Prusa Connect camera token and a fresh config naming the
         camera NAME (default: HOST), with sizes that fit its camera. Use it for a new Pi,
         or to give a Pi a new token.
         Without --token-file you are asked for the token. A token different from the
         Pi's current one gets a new fingerprint, unless --fingerprint imports the one
         the camera is already registered with. --live offers live view in Prusa
         Connect, which needs a token from "Add web camera".
upgrade  Replaces the program and its systemd units on Pis that are already installed.
         Their tokens, config and fingerprints are left alone.
add-local
         Sends the Pi's pictures to a self-hosted prusa-connect server at URL, for a server
         that can't reach the Pi to fetch them (provision-local.sh sets up one that can, with
         no token). They go to its camera NAME, with a token for a service account (asked for
         unless given --token-file). ID (default: local) names the output; use another to add a
         second server, or the same to replace one. URL must be https, unless
         --insecure-http allows http for a test server.
         --keep-token keeps the token the output ID already has on the Pi, to change
         only its settings. --ca-file trusts only the certificate in FILE (PEM) for the
         server, e.g. its self-signed one; leave it out once the server has a certificate
         from a public authority, and the next add-local removes it from the Pi.
remove-local
         Stops sending to the server added as ID (default: local).
remove-cloud
         Stops sending to Prusa Connect, pictures and live view both, on Pis whose pictures
         a self-hosted server gets too. Their Prusa Connect tokens and fingerprints stay on the
         Pis: to go back, set cloud and live to true in config.toml and restart the service.
rtsp     Serves the Pi's live video over RTSP at rtsp://<Pi>:8554/cam0 to anyone on a
         private network, with no password, and prints the address to give the
         prusa-connect server's camera as its stream address.
remove-rtsp
         Stops serving RTSP.
api      Serves the read-only HTTP API (docs/api.md) at http://<Pi>:8555/v1 to anyone
         on a private network, with no password, and prints its address.
remove-api
         Stops serving the API.

Every command builds the program first, checks each Pi has a working camera before
copying anything, installs the program, and waits until the camera and every output work. It also
installs the reboot watchdog, which reboots a Pi whose camera has failed in a way only a
reboot fixes, and turns it on the first time; a Pi where it was turned off keeps it off. If the new
version fails, the previous version and settings are put back. If it runs but an output or the
camera doesn't work, e.g. because a server is down, it stays and is listed as needing attention.

Options:
  --user USER          SSH user (default: rpi)
  --skip-build         Deploy the binary already built in target/
  --skip-camera-check  Deploy even if no camera is detected
  -h, --help

Passwords: set SSHPASS to log in with a password instead of an SSH key (needs sshpass).
sudo on the Pi uses PI_SUDO_PASSWORD, or SSHPASS if that is unset, or asks.
EOF
}

die() {
  printf 'error: %s\n' "$*" >&2
  exit 1
}

step() { printf '  - %s\n' "$*"; }

mode=""
hosts=()
user=rpi
token_file=""
name=""
fingerprint=""
live=false
url=""
server_camera=""
output_id=local
insecure_http=false
keep_token=false
ca_file=""
listen=""
build=true
check_camera=true
while (( $# )); do
  case $1 in
    -h | --help) usage; exit 0 ;;
    --user) user=${2:?--user needs a value}; shift ;;
    --token-file) token_file=${2:?--token-file needs a value}; shift ;;
    --name) name=${2:?--name needs a value}; shift ;;
    --fingerprint) fingerprint=${2:?--fingerprint needs a value}; shift ;;
    --live) live=true ;;
    --url) url=${2:?--url needs a value}; shift ;;
    --server-camera) server_camera=${2:?--server-camera needs a value}; shift ;;
    --id) output_id=${2:?--id needs a value}; shift ;;
    --insecure-http) insecure_http=true ;;
    --keep-token) keep_token=true ;;
    --ca-file) ca_file=${2:?--ca-file needs a value}; shift ;;
    --listen) listen=${2:?--listen needs a value}; shift ;;
    --skip-build) build=false ;;
    --skip-camera-check) check_camera=false ;;
    -*) die "unknown option: $1 (see --help)" ;;
    *) if [[ -z $mode ]]; then mode=$1; else hosts+=("$1"); fi ;;
  esac
  shift
done

case $mode in
  install | add-local | remove-local | rtsp | remove-rtsp | api | remove-api)
    (( ${#hosts[@]} == 1 )) || die "$mode takes exactly one host, since each camera has its own token"
    ;;&
  rtsp | api)
    if [[ -z $listen ]]; then
      if [[ $mode == rtsp ]]; then listen=0.0.0.0:8554; else listen=0.0.0.0:8555; fi
    fi
    # Checked here so the TOML written below needs no escaping; the program checks again.
    [[ $listen =~ ^[0-9.]+:[0-9]+$ ]] || die "--listen must be an IPv4 address and port, e.g. 0.0.0.0:8554"
    ;;
  add-local)
    [[ -n $url && -n $server_camera ]] || die "add-local needs --url and --server-camera"
    # Checked here too so the TOML written below needs no escaping; the program checks again.
    [[ $url =~ ^(https?)://([A-Za-z0-9.-]+)(:[0-9]+)?(/[A-Za-z0-9._~/-]*)?$ ]] ||
      die "--url must look like https://host[:port][/path]"
    scheme=${BASH_REMATCH[1]} url_host=${BASH_REMATCH[2]}
    if [[ $scheme == http ]] && ! $insecure_http; then
      die "--url is http, which sends the token unencrypted; use https, or --insecure-http for a test server"
    fi
    # Pictures go over the LAN, never over Tailscale.
    if [[ $url_host =~ ^100\.(6[4-9]|[7-9][0-9]|1[01][0-9]|12[0-7])\. || $url_host == *.ts.net ]]; then
      die "--url is a Tailscale address; use the server's LAN name or address"
    fi
    [[ $server_camera =~ ^[A-Za-z0-9._-]+$ ]] || die "--server-camera may only contain letters, digits, '.', '-' and '_'"
    if [[ -n $ca_file ]]; then
      [[ $scheme == https ]] || die "--ca-file is for an https --url"
      [[ -r $ca_file ]] || die "can't read $ca_file"
      grep -q -- '-----BEGIN CERTIFICATE-----' "$ca_file" || die "$ca_file holds no PEM certificate"
    fi
    if $keep_token && [[ -n $token_file ]]; then
      die "--keep-token keeps the Pi's token, so it takes no --token-file"
    fi
    ;;&
  add-local | remove-local)
    [[ $output_id =~ ^[A-Za-z0-9_-]+$ ]] || die "--id may only contain letters, digits, '-' and '_'"
    ;;
  install | remove-rtsp | remove-api) ;;
  upgrade | remove-cloud)
    (( ${#hosts[@]} > 0 )) || die "$mode needs at least one host"
    if [[ -n $token_file$name$fingerprint$url$server_camera$ca_file ]] || $live || $keep_token; then
      die "$mode takes no tokens or settings; use install or add-local to change them"
    fi
    ;;
  *) usage >&2; exit 2 ;;
esac
if [[ $mode != add-local ]] && { $keep_token || [[ -n $ca_file ]]; }; then
  die "--keep-token and --ca-file are for add-local"
fi
if [[ -n $fingerprint && ! $fingerprint =~ ^[A-Za-z0-9-]{16,40}$ ]]; then
  die "a fingerprint is 16-40 letters, digits or '-'"
fi
if [[ -n ${SSHPASS:-} ]] && ! command -v sshpass >/dev/null; then
  die "SSHPASS is set but sshpass isn't installed"
fi

token=""
if [[ $mode == install ]] || { [[ $mode == add-local ]] && ! $keep_token; }; then
  if [[ -n $token_file ]]; then
    token=$(<"$token_file")
  elif [[ -t 0 ]]; then
    if [[ $mode == install ]]; then
      read -rsp "Prusa Connect token for ${hosts[0]}: " token
    else
      read -rsp "Token of ${hosts[0]}'s service account on $url: " token
    fi
    echo
  else
    die "no token: pass --token-file, or run in a terminal to be asked for it"
  fi
  token=${token//[[:space:]]/}
  [[ $token =~ ^[[:graph:]]+$ ]] || die "the token is empty or has invalid characters"
fi

work=$(mktemp -d "${XDG_RUNTIME_DIR:-/tmp}/pcc-deploy.XXXXXX")
cleanup() {
  local socket
  for socket in "$work"/ssh-*; do
    [[ -S $socket ]] && ssh -o ControlPath="$socket" -O exit placeholder 2>/dev/null
  done
  rm -rf "$work"
}
trap cleanup EXIT

# One connection per Pi, shared by every command, so a password is typed at most once.
ssh_opts=(
  -o ConnectTimeout=10 -o ServerAliveInterval=15 -o ServerAliveCountMax=4
  -o StrictHostKeyChecking=accept-new
  -o ControlMaster=auto -o "ControlPath=$work/ssh-%C" -o ControlPersist=120
)

# Callers pass remote commands as strings built here, so expanding them locally is intended.
# shellcheck disable=SC2029
remote() {
  local host=$1
  shift
  if [[ -n ${SSHPASS:-} ]]; then
    sshpass -e ssh -o PreferredAuthentications=password,keyboard-interactive "${ssh_opts[@]}" "$user@$host" "$@"
  else
    ssh "${ssh_opts[@]}" "$user@$host" "$@"
  fi
}

sudo_password=${PI_SUDO_PASSWORD:-${SSHPASS:-}}

# Runs COMMAND as root on HOST, with whatever sudo needs.
remote_sudo() {
  local host=$1 command=$2
  if remote "$host" sudo -n true 2>/dev/null; then
    remote "$host" "sudo -n $command" </dev/null
    return
  fi
  if [[ -z $sudo_password ]]; then
    [[ -t 0 ]] || { echo "ERROR: sudo on $host needs a password; set PI_SUDO_PASSWORD" >&2; return 1; }
    read -rsp "sudo password for $user@$host: " sudo_password
    echo
  fi
  printf '%s\n' "$sudo_password" | remote "$host" "sudo -S -p '' $command"
}

if $build; then
  if command -v rustup >/dev/null && ! rustup target list --installed | grep -qx "$TARGET"; then
    die "the $TARGET target is missing; run: rustup target add $TARGET"
  fi
  echo "==> building for $TARGET"
  (cd "$repo" && cargo build --quiet --release --target "$TARGET")
fi
binary=$repo/target/$TARGET/release/prusa-connect-camera
[[ -x $binary ]] || die "no binary at $binary; run without --skip-build"

# Writes the files for HOST into DIR, with checksums so the Pi can verify the transfer.
make_bundle() {
  local host=$1 dir=$2 sensor=$3 files
  mkdir -p "$dir"
  cp "$binary" "$repo/packaging/prusa-connect-camera.service" \
    "$repo/packaging/prusa-connect-camera-watchdog.service" "$repo/deploy/remote.sh" "$dir/"
  files=(prusa-connect-camera prusa-connect-camera.service prusa-connect-camera-watchdog.service
    remote.sh)
  if [[ $mode == install ]]; then
    printf '%s\n' "$token" >"$dir/token"
    write_config "${name:-$host}" "$live" "$sensor" <"$repo/config.example.toml" >"$dir/config.toml"
    files+=(token config.toml)
  elif [[ $mode == add-local ]]; then
    if ! $keep_token; then
      printf '%s\n' "$token" >"$dir/token"
      files+=(token)
    fi
    if [[ -n $ca_file ]]; then
      cp "$ca_file" "$dir/ca.pem"
      files+=(ca.pem)
    fi
    write_output >"$dir/output.toml"
    files+=(output.toml)
  elif [[ $mode == rtsp || $mode == api ]]; then
    write_listener "$mode" >"$dir/$mode.toml"
    files+=("$mode.toml")
  fi
  (cd "$dir" && sha256sum -- "${files[@]}" >SHA256SUMS)
}

# Copies the example config from stdin to stdout with the camera's name set, live view turned
# on when LIVE is true, and sizes that fit SENSOR. The config's defaults suit Camera Module v2.
write_config() {
  local value=$1 live=$2 sensor=$3 line
  local width="" height="" live_mode=""
  # Camera Module 3 is 16:9. Its 2x2-binned mode sees the whole sensor, about as many pixels as
  # the default snapshot size, while the v2's 4:3 sizes would cut off the sides.
  if [[ $sensor == imx708* ]]; then
    width=2304 height=1296 live_mode=2304:1296
  fi
  value=${value//\\/\\\\}
  value=${value//\"/\\\"}
  while IFS= read -r line; do
    if [[ $line == 'name = '* ]]; then
      printf 'name = "%s"\n' "$value"
    elif [[ $line == '# live = false' ]] && $live; then
      printf 'live = true\n'
    elif [[ $line == '# width = '* && -n $width ]]; then
      printf 'width = %s\n' "$width"
    elif [[ $line == '# height = '* && -n $height ]]; then
      printf 'height = %s\n' "$height"
    elif [[ $line == '# live_mode = '* && -n $live_mode ]]; then
      printf 'live_mode = "%s"\n' "$live_mode"
    else
      printf '%s\n' "$line"
    fi
  done
}

# The drop-in for add-local's output. Its values were checked above and need no escaping.
write_output() {
  printf '%s\n' \
    "# Written by deploy/deploy.sh add-local. Its token is in the credential cam0-$output_id;" \
    "# deploy/deploy.sh remove-local --id $output_id removes both." \
    '[[output]]' \
    'type = "connect-local"' \
    "id = \"$output_id\"" \
    "url = \"$url\"" \
    "server_camera = \"$server_camera\""
  if $insecure_http; then
    printf 'insecure_http = true\n'
  fi
  # remote.sh installs ca.pem here.
  if [[ -n $ca_file ]]; then
    printf 'ca_file = "/etc/prusa-connect-camera/local-%s-ca.pem"\n' "$output_id"
  fi
}

# The drop-in for rtsp or api. Its value was checked above and needs no escaping.
write_listener() {
  printf '%s\n' \
    "# Written by deploy/deploy.sh $1; deploy/deploy.sh remove-$1 removes it." \
    "[$1]" \
    "listen = \"$listen\""
}

deploy_host() {
  local host=$1 bundle=$work/bundle-$1 dir args sensor status=0
  echo "==> $host: $mode"

  remote "$host" bash -s -- "$mode" "$check_camera" <"$repo/deploy/preflight.sh" |
    tee "$work/preflight-$host"
  (( PIPESTATUS[0] == 0 )) || return 1
  sensor=$(sed -n 's/.*, camera: \([^,]*\), service: .*/\1/p' "$work/preflight-$host")
  if [[ $mode == install && $sensor != imx219* && $sensor != imx708* ]]; then
    step "the config's sizes are tuned for Camera Module v2; check they fit this camera ($sensor)"
  fi

  make_bundle "$host" "$bundle" "$sensor"
  dir=$(remote "$host" mktemp -d) || return 1
  step "copying files"
  if tar -C "$bundle" -cf - . | remote "$host" tar -C "$dir" -xf -; then
    args="$mode"
    [[ -n $fingerprint ]] && args+=" --fingerprint $fingerprint"
    [[ $mode == *-local ]] && args+=" --id $output_id"
    [[ $mode == add-local ]] && $keep_token && args+=" --keep-token"
    remote_sudo "$host" "bash $dir/remote.sh $args" || status=$?
  else
    status=1
  fi
  # remote.sh deletes the files itself, but not if sudo or the copy failed.
  remote "$host" rm -rf "$dir" || true
  rm -rf "$bundle"
  return "$status"
}

succeeded=()
attention=()
failed=()
for host in "${hosts[@]}"; do
  status=0
  deploy_host "$host" || status=$?
  case $status in
    0) succeeded+=("$host") ;;
    3) attention+=("$host") ;;
    *) failed+=("$host") ;;
  esac
done

echo
echo "Deployed:        ${succeeded[*]:-none}"
if (( ${#attention[@]} > 0 )); then
  echo "Needs attention: ${attention[*]} (running the new version; see its outputs above)"
fi
if (( ${#failed[@]} > 0 )); then
  echo "Failed:          ${failed[*]}"
  exit 1
fi
