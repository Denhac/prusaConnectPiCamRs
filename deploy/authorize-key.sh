#!/usr/bin/env bash
# Lets an SSH key sign in on Raspberry Pis, so deploys need no login password. Run with --help
# for usage.
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: deploy/authorize-key.sh --key FILE.pub [--user USER] HOST...

Adds the public key in FILE.pub to USER's authorized_keys on every HOST, then checks that the
key signs in. A Pi that already takes the key is left alone, so running it again is safe.
Nothing else changes: the password still works, and sudo still asks for it.

Options:
  --key FILE.pub  The public key. Its private half must be beside it, or in your ssh agent.
  --user USER     SSH user (default: rpi)
  -h, --help

The login password comes from SSHPASS, or is asked for once and used for every Pi: in the
terminal, or without one through the program SSH_ASKPASS names (needs sshpass).

Each Pi's host key must already be in your known_hosts, so the password only goes to a Pi you
have connected to before. For a new Pi, run ssh USER@HOST once and check its key.
EOF
}

die() {
  printf 'error: %s\n' "$*" >&2
  exit 1
}

key=""
user=rpi
hosts=()
while (( $# )); do
  case $1 in
    -h | --help) usage; exit 0 ;;
    --key) key=${2:?--key needs a value}; shift ;;
    --user) user=${2:?--user needs a value}; shift ;;
    -*) die "unknown option: $1 (see --help)" ;;
    *) hosts+=("$1") ;;
  esac
  shift
done
[[ -n $key ]] && (( ${#hosts[@]} > 0 )) || { usage >&2; exit 2; }
[[ $key == *.pub ]] || die "--key takes the public key, a file ending in .pub"
ssh-keygen -l -f "$key" >/dev/null || die "$key holds no public key"

ssh_opts=(-o ConnectTimeout=10 -o StrictHostKeyChecking=yes -o LogLevel=ERROR)

# Whether HOST takes this key, and not another the agent holds.
key_works() {
  ssh "${ssh_opts[@]}" -o BatchMode=yes -o PreferredAuthentications=publickey \
    -o IdentitiesOnly=yes -o IdentityFile="${key%.pub}" "$user@$1" true </dev/null 2>/dev/null
}

password=${SSHPASS:-}
ask_password() {
  local prompt="Password for $user on the Pis"
  if [[ -t 0 ]]; then
    read -rsp "$prompt: " password
    echo >&2
  elif [[ -n ${SSH_ASKPASS:-} ]]; then
    password=$("$SSH_ASKPASS" "$prompt") || die "no password given"
  else
    die "no way to ask for the password: set SSHPASS, or run in a terminal"
  fi
  [[ -n $password ]] || die "no password given"
}

failed=()
for host in "${hosts[@]}"; do
  if key_works "$host"; then
    echo "$host: already takes the key"
    continue
  fi
  command -v sshpass >/dev/null || die "needs sshpass"
  [[ -n $password ]] || ask_password
  # The remote script adds a missing newline at the end of the file first, so the key gets a
  # line of its own.
  # shellcheck disable=SC2016 # the remote shell expands it.
  if SSHPASS=$password sshpass -e ssh "${ssh_opts[@]}" -o PubkeyAuthentication=no \
    -o PreferredAuthentications=password,keyboard-interactive -o NumberOfPasswordPrompts=1 \
    "$user@$host" '
      set -e
      umask 077
      IFS= read -r key
      mkdir -p ~/.ssh
      file=~/.ssh/authorized_keys
      touch "$file"
      if ! grep -qxF -- "$key" "$file"; then
        [ -z "$(tail -c 1 "$file")" ] || echo >>"$file"
        printf "%s\n" "$key" >>"$file"
      fi
    ' <"$key" && key_works "$host"; then
    echo "$host: key added"
  else
    echo "$host: FAILED" >&2
    failed+=("$host")
  fi
done
(( ${#failed[@]} == 0 )) || die "the key doesn't sign in on: ${failed[*]}"
