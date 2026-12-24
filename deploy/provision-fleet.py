#!/usr/bin/env python3
"""Sets up every camera Pi on a self-hosted prusa-connect server, from one list.

  deploy/provision-fleet.py list             the server's printers, and the cameras on them
  deploy/provision-fleet.py apply [HOST...]  set up every Pi in the list, or only HOST...
  deploy/provision-fleet.py status           whether the server gets each camera's pictures

The list is a TOML file (--file, default local/fleet.toml, which git ignores):

  server = "https://connect.example.org"

  [[camera]]
  host = "camera-pi-1"        # what ssh takes
  printer = "MK4S Green"      # the printer's name on the server, or its device id
  # name = "camera-pi-1"      # the camera's name on the server (default: host)

  [admin]                     # optional: an administrator whose password is kept on a Pi
  host = "connect-pi"         # the Pi, which must reach the server too
  user = "camera-admin"
  password_file = "/etc/example/admin_password"

apply checks the whole list first: that every printer exists, and that every Pi can be
signed in to and takes the sudo password. Then it runs provision-local.sh for the first Pi, and
once that has worked, for all the others at the same time. The server fetches the pictures from
the Pis, which hold no token, so nothing expires. Run it again when a Pi's LAN address or its
printer changes.

With [admin], root on that Pi signs in with the password there, and only the session comes
back: the password never leaves the Pi. Without it, the administrator's login comes from
PC_ADMIN_USER and PC_ADMIN_PASSWORD, or is asked for. The session is signed out at the end.

sudo on the Pis uses PI_SUDO_PASSWORD, or SSHPASS if that is unset, or asks once. Questions
are asked in the terminal, or without one through the program SSH_ASKPASS names.
"""

import argparse
import concurrent.futures
import datetime
import email.utils
import getpass
import http.cookies
import json
import os
import pathlib
import re
import shlex
import subprocess
import sys
import tomllib
import urllib.error
import urllib.parse
import urllib.request

REPO = pathlib.Path(__file__).resolve().parent.parent
SSH_USER = "rpi"  # as provision-local.sh and deploy.sh sign in
SESSION_COOKIE = "pcl_session"
# The server keeps showing the last still it got from a Pi that stopped answering.
OLD_STILL = 5 * 60  # seconds

# Runs as root on the [admin] Pi: SERVER USER PASSWORD_FILE. Prints the session's token, and on
# failure only the status or the kind of error, never anything that could hold the password.
REMOTE_LOGIN = '''
import http.cookies, json, sys, urllib.error, urllib.request
url, user, path = sys.argv[1:]
try:
    password = open(path).read().rstrip("\\r\\n")
    request = urllib.request.Request(url + "/api/v1/auth/login", method="POST",
        data=json.dumps({"username": user, "password": password}).encode(),
        headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(request, timeout=30) as response:
        cookies = http.cookies.SimpleCookie()
        for header in response.headers.get_all("Set-Cookie", []):
            cookies.load(header)
    print(cookies["COOKIE"].value)
except urllib.error.HTTPError as error:
    sys.exit(f"login-failed HTTP {error.code}")
except Exception as error:
    sys.exit(f"login-failed {type(error).__name__}")
'''.replace("COOKIE", SESSION_COOKIE)


def die(message):
    sys.exit(f"error: {message}")


def ask(prompt, secret=True):
    """Asks in the terminal, or through SSH_ASKPASS when there is none."""
    if sys.stdin.isatty():
        answer = getpass.getpass(f"{prompt}: ") if secret else input(f"{prompt}: ")
    elif askpass := os.environ.get("SSH_ASKPASS"):
        result = subprocess.run([askpass, prompt], stdout=subprocess.PIPE, text=True)
        answer = result.stdout.removesuffix("\n") if result.returncode == 0 else ""
    else:
        die(f"no way to ask for: {prompt}. Run in a terminal, or see --help for the variables")
    return answer or die(f"nothing given for: {prompt}")


class Server:
    """The server's HTTP API, in an administrator's session, which ends with the block."""

    def __init__(self, url, session=None):
        self.url = url
        self.session = session

    def login(self, user, password):
        body = {"username": user, "password": password}
        with self.request("POST", "/api/v1/auth/login", body) as response:
            cookies = http.cookies.SimpleCookie()
            for header in response.headers.get_all("Set-Cookie", []):
                cookies.load(header)
        if SESSION_COOKIE not in cookies:
            die("the server signed in without giving a session")
        self.session = cookies[SESSION_COOKIE].value

    def __enter__(self):
        return self

    def __exit__(self, *_):
        try:
            self.call("POST", "/api/v1/auth/logout")
        except SystemExit as error:
            print(f"couldn't sign out: {error}", file=sys.stderr)

    def open(self, method, path, body=None):
        request = urllib.request.Request(self.url + path, method=method)
        if self.session:
            request.add_header("Authorization", f"Bearer {self.session}")
        if body is not None:
            request.data = json.dumps(body).encode()
            request.add_header("Content-Type", "application/json")
        return urllib.request.urlopen(request, timeout=30)

    def request(self, method, path, body=None):
        """Like open, but a refusal or no answer ends the program and says why."""
        try:
            return self.open(method, path, body)
        except urllib.error.HTTPError as error:
            try:
                problem = json.load(error)
                detail = " ".join(str(problem.get(k, "")) for k in ("code", "title", "detail"))
            except ValueError:
                detail = ""
            die(f"{method} {path} answered HTTP {error.code} {detail}".rstrip())
        except urllib.error.URLError as error:
            die(f"can't reach {self.url}: {error.reason}")

    def call(self, method, path, body=None):
        with self.request(method, path, body) as response:
            data = response.read()
        return json.loads(data) if data else None

    def printers(self):
        found = []
        while True:
            page = self.call("GET", f"/api/v1/devices?limit=100&offset={len(found)}")
            items = page["items"] or []
            found += items
            if not items or len(found) >= page["total"]:
                # Cameras are devices too, and a retired printer's id names nothing now.
                return [d for d in found if d.get("kind") == "printer" and not d.get("retired")]

    def cameras(self):
        return {c["name"]: c for c in self.call("GET", "/api/v1/cameras")["items"] or []}

    def picture_age(self, camera):
        """How old the camera's newest still is, or None when the server has none to show."""
        path = f"/api/v1/cameras/{urllib.parse.quote(camera)}/snapshot"
        try:
            with self.open("GET", path) as response:
                modified = response.headers.get("Last-Modified")
                if response.status != 200 or not modified:
                    return None
        except urllib.error.HTTPError:
            return None
        taken = email.utils.parsedate_to_datetime(modified)
        return max(0, int((datetime.datetime.now(datetime.UTC) - taken).total_seconds()))


def read_list(path):
    try:
        data = tomllib.loads(path.read_text())
    except FileNotFoundError:
        die(f"no list at {path}; see --help for what goes in it")
    except tomllib.TOMLDecodeError as error:
        die(f"{path}: {error}")
    server = str(data.get("server", "")).rstrip("/")
    if not server.startswith("https://"):
        die(f"{path}: server must be an https:// address")
    admin = data.get("admin")
    if admin is not None and admin.keys() != {"host", "user", "password_file"}:
        die(f"{path}: [admin] takes a host, a user and a password_file")
    cameras = data.get("camera", [])
    for camera in cameras:
        if unknown := camera.keys() - {"host", "printer", "name"}:
            die(f"{path}: unknown setting {', '.join(sorted(unknown))}")
        if not camera.get("host") or not camera.get("printer"):
            die(f"{path}: every [[camera]] needs a host and a printer")
        camera.setdefault("name", camera["host"])
    # A name that starts with "-" would be read as an option by ssh.
    for host in [c["host"] for c in cameras] + ([admin["host"]] if admin else []):
        if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9.-]*", host):
            die(f"{path}: {host!r} isn't a host name")
    for key in ("host", "name"):
        values = [c[key] for c in cameras]
        if repeated := {v for v in values if values.count(v) > 1}:
            die(f"{path}: {key} {', '.join(sorted(repeated))} is there twice")
    return server, admin, cameras


def find_printer(wanted, printers):
    """The one printer called WANTED, or with that id. Returns it, or says why there is none."""
    found = [p for p in printers if p["id"] == wanted]
    found = found or [p for p in printers if p["name"].casefold() == wanted.casefold()]
    if len(found) == 1:
        return found[0], None
    if found:
        return None, f"{len(found)} printers are called {wanted!r}; use the device id"
    return None, f"no printer is called {wanted!r}"


class Sudo:
    """Runs commands as root on the Pis, asking for the sudo password when it's first needed."""

    def __init__(self):
        self.given = os.environ.get("PI_SUDO_PASSWORD") or os.environ.get("SSHPASS")

    @property
    def password(self):
        self.given = self.given or ask(f"sudo password for {SSH_USER} on the Pis")
        return self.given

    def run(self, host, *command):
        # -k makes sudo check the password even while a recent sudo means it needs none.
        return subprocess.run(
            [*ssh(host), "sudo -k -S -p '' " + shlex.join(command)],
            input=self.password + "\n", capture_output=True, text=True,
        )


def ssh(host):
    return ["ssh", "-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", f"{SSH_USER}@{host}"]


def check_pi(host, sudo):
    """Why HOST can't be deployed to, or None."""
    login = subprocess.run(
        [*ssh(host), "true"], stdin=subprocess.DEVNULL, capture_output=True, text=True
    )
    if login.returncode != 0:
        return f"can't sign in: {login.stderr.strip() or 'ssh failed'} (see authorize-key.sh)"
    return None if sudo.run(host, "true").returncode == 0 else "sudo refused the password"


def login_on_pi(url, admin, sudo):
    """A session's token, from signing in on the [admin] Pi with the password kept there."""
    if problem := check_pi(admin["host"], sudo):
        die(f"{admin['host']}: {problem}")
    result = sudo.run(
        admin["host"], "python3", "-I", "-c", REMOTE_LOGIN,
        url, admin["user"], admin["password_file"],
    )
    token = result.stdout.strip()
    if result.returncode != 0 or not re.fullmatch(r"[A-Za-z0-9._~+/=-]+", token):
        # Only what REMOTE_LOGIN words itself: anything else might quote what it read.
        reason = re.search(r"^login-failed ([A-Za-z0-9 ]+)$", result.stderr, re.MULTILINE)
        why = reason[1] if reason else "no session came back"
        die(f"signing in as {admin['user']} on {admin['host']} failed: {why}")
    return token


def table(rows):
    widths = [max(len(str(cell)) for cell in column) for column in zip(*rows)]
    for row in rows:
        print("  " + "  ".join(str(c).ljust(w) for c, w in zip(row, widths)).rstrip())


def show_list(server):
    printers = server.printers()
    cameras = server.cameras()
    rows = [("PRINTER", "MODEL", "STATE", "CAMERAS", "DEVICE ID")]
    for p in sorted(printers, key=lambda p: p["name"].casefold()):
        watching = [name for name, c in cameras.items() if c.get("device_id") == p["id"]]
        state = "connected" if p.get("connected") else "offline"
        rows.append((p["name"], p.get("model", ""), state, ", ".join(watching) or "-", p["id"]))
    table(rows)
    if loose := [name for name, c in cameras.items() if not c.get("device_id")]:
        print(f"\n  Cameras on no printer: {', '.join(loose)}")


def show_status(server, wanted):
    names = {p["id"]: p["name"] for p in server.printers()}
    cameras = server.cameras()
    rows = [("CAMERA", "PRINTER", "PICTURE", "LIVE VIEW")]
    good = True
    for entry in wanted:
        camera = cameras.get(entry["name"])
        if camera is None:
            rows.append((entry["name"], "-", "not on the server", "-"))
            good = False
            continue
        age = server.picture_age(entry["name"])
        old = age is not None and age > OLD_STILL
        good = good and age is not None and not old
        rows.append((
            entry["name"],
            names.get(camera.get("device_id"), "none"),
            "none" if age is None else f"{age // 60} min old: TOO OLD" if old else f"{age}s old",
            "yes" if camera.get("watch") else "no",
        ))
    table(rows)
    return good


def apply(server, wanted, sudo):
    printers = server.printers()
    problems = []
    for entry in wanted:
        entry["found"], problem = find_printer(entry["printer"], printers)
        if problem:
            problems.append(f"{entry['host']}: {problem}")
    if problems:
        print("The server's printers:", ", ".join(sorted(p["name"] for p in printers)) or "none")
        die("nothing was changed:\n  " + "\n  ".join(problems))

    for entry in wanted:
        if problem := check_pi(entry["host"], sudo):
            problems.append(f"{entry['host']}: {problem}")
    if problems:
        die("nothing was changed:\n  " + "\n  ".join(problems))

    print("Setting up:")
    table([(e["host"], "->", e["found"]["name"], f"as camera {e['name']}") for e in wanted])
    environment = os.environ | {
        "PC_ADMIN_SESSION": server.session,
        "PI_SUDO_PASSWORD": sudo.password,
    }
    # deploy.sh would sign in with SSHPASS in place of the key that was just checked.
    environment.pop("SSHPASS", None)

    def provision(entry):
        command = [
            REPO / "deploy/provision-local.sh", entry["host"], "--server", server.url,
            "--camera", entry["name"], "--printer", entry["found"]["id"],
        ]
        result = subprocess.run(
            command, env=environment, stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
        )
        return entry["host"], result

    # The first Pi alone, so a mistake that would break them all breaks one.
    first, *others = wanted
    host, result = provision(first)
    print(f"\n{result.stdout}", end="", flush=True)
    if result.returncode != 0:
        untouched = ", ".join(e["host"] for e in others)
        die(f"{host} failed" + (f"; these were left alone: {untouched}" if others else ""))
    failed = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool:
        for work in concurrent.futures.as_completed(pool.submit(provision, e) for e in others):
            host, result = work.result()
            print(f"\n{result.stdout}", end="", flush=True)
            if result.returncode != 0:
                failed.append(host)
    return failed


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("command", choices=("list", "apply", "status"))
    parser.add_argument("hosts", nargs="*", metavar="HOST")
    parser.add_argument("--file", type=pathlib.Path, default=REPO / "local/fleet.toml")
    options = parser.parse_args()

    url, admin, wanted = read_list(options.file)
    if options.hosts:
        if options.command != "apply":
            die(f"{options.command} takes no hosts")
        if missing := set(options.hosts) - {c["host"] for c in wanted}:
            die(f"not in {options.file}: {', '.join(sorted(missing))}")
        wanted = [c for c in wanted if c["host"] in options.hosts]
    if options.command != "list" and not wanted:
        die(f"{options.file} has no [[camera]]")

    sudo = Sudo()
    server = Server(url)
    if admin:
        server.session = login_on_pi(url, admin, sudo)
    else:
        user = os.environ.get("PC_ADMIN_USER") or ask(f"Administrator on {url}", secret=False)
        server.login(user, os.environ.get("PC_ADMIN_PASSWORD") or ask(f"Password for {user}"))
    with server:
        if options.command == "list":
            show_list(server)
            return
        failed = apply(server, wanted, sudo) if options.command == "apply" else []
        print()
        good = show_status(server, wanted)
        if failed:
            die(f"failed: {', '.join(failed)}; see their output above")
        if not good:
            die("the server has no recent picture from every camera. Someone watching live view "
                "pauses the stills; otherwise look at prusa-connect-camera status on the Pi")


if __name__ == "__main__":
    main()
