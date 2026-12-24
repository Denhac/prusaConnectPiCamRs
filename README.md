# prusaConnectCamera

Uploads snapshots from Raspberry Pi cameras to [Prusa Connect](https://connect.prusa3d.com),
so a printer without its own camera gets one in the Connect dashboard. A
[self-hosted prusa-connect server](#self-hosted-prusa-connect) can show them too, or instead.

It runs as one small service per Pi. It keeps `rpicam-vid` streaming at a low frame rate and
uploads the newest frame every 15 seconds. Because the camera stays running, exposure and white
balance stay settled, unlike starting `rpicam-still` for every snapshot.

**Status:** early. Runs on a Raspberry Pi 4 with a Camera Module v2 or 3 under Raspberry Pi OS
Trixie, with snapshots and [live view](#live-view) in Prusa Connect.
On a Camera Module v2 at the default 2048x1536, JPEG quality 50 and one upload every 15 seconds it uses about 5% of
one core and 70 MB of memory, and uploads about 240 KB at a time: 1.4 GB a day, 42 GB a month.
Full resolution (3280x2464) at quality 85 costs about 12% of a core and 8.6 GB a day. Most of
the CPU goes to `rpicam-vid` encoding a JPEG every second.

## Requirements

- A Raspberry Pi with a camera on its camera connector (developed for the Pi 4).
- Raspberry Pi OS Bookworm or newer, preferably 64-bit, with `rpicam-apps` installed
  (`sudo apt install rpicam-apps-lite` on Lite images). Check the camera works with
  `rpicam-hello --list-cameras`.
- A camera added in Prusa Connect: open the printer, go to **Camera**, click
  **Add new other camera** and copy its token.

## Build

Cross-compile a static binary on a Linux PC with `clang` installed, then copy
`target/aarch64-unknown-linux-musl/release/prusa-connect-camera` to the Pi:

```shell
rustup target add aarch64-unknown-linux-musl
cargo build --release --target aarch64-unknown-linux-musl
```

Or build on the Pi itself, which is slower but needs nothing else:

```shell
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
cargo build --release
```

## Deploy over SSH

`deploy/deploy.sh` builds the program and sets it up on Pis over SSH. Before copying anything,
it checks that each Pi runs 64-bit Raspberry Pi OS and has a working camera. `install` also fits
the config to the camera: the defaults suit Camera Module v2, and a Camera Module 3 gets its 16:9
sizes.

```shell
# A new Pi, or a new token. Asks for the token unless given --token-file.
deploy/deploy.sh install camera-pi-1
# A new program version for Pis already installed. Tokens, config and fingerprints are kept.
deploy/deploy.sh upgrade camera-pi-2 camera-pi-1
```

`install` takes one Pi at a time because each camera has its own token, and it replaces that
Pi's config. A new token gets a new fingerprint; `--fingerprint` imports one the camera is
already registered with. Both commands wait for each Pi's first upload, and `upgrade` restores
the previous program if the new one fails. Run `deploy/deploy.sh --help` for every option.

Signing in with an SSH key is easiest. This adds one to the `rpi` user of each Pi, asking for the
login password once:

```shell
deploy/authorize-key.sh --key ~/.ssh/id_ed25519.pub camera-pi-1 camera-pi-2
```

Without SSH keys on the Pis, set `SSHPASS` to the login password (needs `sshpass`). sudo uses
`PI_SUDO_PASSWORD`, or `SSHPASS` when that is unset, or asks.

## Install by hand

These are the steps `deploy/deploy.sh install` runs for you.

```shell
sudo install -m 755 target/release/prusa-connect-camera /usr/local/bin/  # or the copied binary
sudo install -d /etc/prusa-connect-camera
sudo install -d -m 700 /etc/prusa-connect-camera/credentials
sudo install -m 644 config.example.toml /etc/prusa-connect-camera/config.toml
# Paste the token, press Enter, then Ctrl-D:
sudo sh -c 'umask 077; cat > /etc/prusa-connect-camera/credentials/cam0'
sudo install -m 644 packaging/prusa-connect-camera.service /etc/systemd/system/
sudo install -m 644 packaging/prusa-connect-camera-watchdog.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now prusa-connect-camera-watchdog  # optional, see below
```

Edit `/etc/prusa-connect-camera/config.toml`, then check the setup with one upload before
enabling the service:

```shell
sudo CREDENTIALS_DIRECTORY=/etc/prusa-connect-camera/credentials prusa-connect-camera test
sudo systemctl enable --now prusa-connect-camera
journalctl -u prusa-connect-camera -f
```

`test` and `snapshot` need the camera to themselves, so stop the service before running them.

Only the first successful upload is logged. For a line per upload, add
`Environment=RUST_LOG=prusa_connect_camera=debug` to the unit with `systemctl edit`. Tokens
are kept out of the logs at every level.

### Fingerprints

Prusa Connect ties a camera's token to the fingerprint sent with its first upload. Each camera's
fingerprint is generated on first use and kept in `/var/lib/prusa-connect-camera/<id>.fingerprint`.
If the camera was already registered by another uploader, import that fingerprint before the
first upload:

```shell
sudo prusa-connect-camera fingerprint import <fingerprint>
```

A camera rejected with "Camera access denied" has the wrong token or is registered with a
different fingerprint. Delete and re-add it in Prusa Connect to start over, and install within
15 minutes of adding it: Prusa Connect rejects a new camera's token if it isn't used by then.

### More than one camera

Add a `[[camera]]` section per camera (see [config.example.toml](config.example.toml)), each
with its own token from Prusa Connect, and a matching `LoadCredential=` line in the unit.

### When the camera fails: the reboot watchdog

A camera that stops sending frames gets `rpicam-vid` restarted every 30 seconds. That fixes most
hiccups, but not a hung camera driver. On a Pi 4 the sensor can drop off its bus
(`imx708_start_streaming failed to set common settings` in `journalctl -k`), and the ISP driver
then waits forever for buffers that never come back. `rpicam-vid` is then stuck in the kernel:
SIGKILL can't end it, the driver can't be unloaded while it's inside, and only a reboot brings
the camera back. The service logs this once, as `rpicam-vid (pid …) is still there 30s after
SIGKILL`, and `status` shows the camera as `stuck`.

The service runs unprivileged and can't reboot, so a second service does it:
`prusa-connect-camera-watchdog`, running `prusa-connect-camera watchdog` as root. `deploy.sh`
installs and turns it on. It reboots the Pi when:

- a thread of the camera service has been stuck in the kernel (state D) for 3 minutes. It reads
  this from the kernel itself, and logs which driver function the thread is stuck in.
- a camera has sent no frame for 30 minutes, though `rpicam-vid` kept being restarted. A reboot
  powers the camera off and on, and detects it again.

It waits until the Pi has been up 10 minutes. When a reboot doesn't help, it waits 1 hour before
the next, then 4 hours, then 24 hours, so a dead or unplugged camera costs a reboot a day at most.
The count starts over once every camera sends frames again. On a Pi that also runs something
that matters more than its camera, such as a prusa-connect server, change the limits or turn it
off:

```shell
sudo systemctl edit prusa-connect-camera-watchdog   # e.g. ExecStart= then ExecStart=… --no-frames-after 0
sudo systemctl disable --now prusa-connect-camera-watchdog
journalctl -u prusa-connect-camera-watchdog          # what it saw and why it rebooted
```

Raspberry Pi OS keeps the journal in memory, so a reboot loses the log of why it happened. The
watchdog also keeps the time and reason of its last reboot in
`/var/lib/prusa-connect-camera-watchdog/reboots.json`, and logs them when it starts. `--dry-run`
logs when it would reboot without rebooting.

## Live view

Prusa Connect can also show a live stream from the camera, with a play button over its picture.
For this the program acts as a Prusa "web camera": it speaks the same signaling and WebRTC
protocol as Prusa's browser webcam app, and streams H.264 from the Pi's hardware encoder while
someone watches. Snapshots pause during that time and resume afterwards.

1. In Prusa Connect, open the printer's **Camera** tab and add a **web camera** rather than
   "Add new other camera", and copy its token.
2. Within 15 minutes, install with live view turned on:

   ```shell
   deploy/deploy.sh install camera-pi-1 --live
   ```

   Or set `live = true` in the camera's section of the config.

- One viewer at a time, as with Prusa's webcam. Connect asks for SD, HD or Full HD, and all show
  the camera's whole view, with the shape of `live_mode`: 640x480, 1280x960 and 1640x1232 on a
  Camera Module v2, 640x360, 1280x720 and 1920x1080 on a Camera Module 3.
- On a Pi 4 a stream costs about 8% of one core.
- If the camera sends no video for a minute, the session ends rather than showing a frozen
  picture, and the camera goes back to snapshots.
- The viewer connects directly when it can: on the LAN, or through NAT with
  STUN. Otherwise the stream goes through Prusa's TURN relay, which Prusa limits to SD on free
  accounts.
- The protocol is undocumented. It follows Prusa's webcam app (version 0.3.6) and may change.

## Self-hosted prusa-connect

A self-hosted [prusa-connect](https://github.com/prusa3d/prusa-connect) server can show the same
camera, at the same time as Prusa Connect or instead of it. The server fetches the stills and live
view from the Pi over the LAN, so the Pi holds no token and nothing expires. Tested with
prusa-connect 0.1.0-beta.4, which is a beta whose API may still change;
[docs/design/compat.md](docs/design/compat.md) lists what this relies on.

`deploy/provision-local.sh` sets it up in one command, logged in as an administrator:

```shell
deploy/provision-local.sh camera-pi-1 --server https://connect.example.org --printer <device id>
```

It turns on [the Pi's camera API](#the-pis-camera-api) and
[RTSP](#live-view-on-the-self-hosted-server-rtsp), adds the camera to the server with their
addresses, and checks that the server fetches a still. If it can't, the camera's earlier settings
are put back. On a Pi that used to send its stills to the server, it then removes that output and
revokes its token.

For several Pis, `deploy/provision-fleet.py` runs it for each one in a list, and looks the
printers up by name. The list is `local/fleet.toml`, which git ignores:

```toml
server = "https://connect.example.org"

[[camera]]
host = "camera-pi-1"
printer = "MK4S Green"  # its name on the server, or its device id
```

```shell
deploy/provision-fleet.py list      # the server's printers, and the cameras on them
deploy/provision-fleet.py apply     # set up every Pi in the list; name some to do only those
deploy/provision-fleet.py status    # whether the server gets each camera's pictures
```

`apply` changes nothing unless every printer exists and every Pi takes your SSH key and the sudo
password. An `[admin]` section names an administrator whose password is kept in a root-only file
on a Pi: the script then signs in there, and the password never leaves that Pi.

- **Keep each Pi's LAN address fixed** on the router. The server uses the address, so run `apply`
  (or `provision-local.sh`) again if it changes.
- **Anyone on the LAN can fetch the pictures** from the Pi, as with live view: there is no
  password, and they aren't encrypted. Only private networks may connect.
- **Stills pause while anyone watches live view.** The server shows the last one until then.
- **When a Pi stops answering,** the server also keeps showing its last still.
  `provision-fleet.py status` points out stills that are too old.

To stop sending to Prusa Connect once the server has the camera, run
`deploy/deploy.sh remove-cloud camera-pi-1`. It takes several Pis at once, turns Prusa Connect's
live view off with it, and refuses a camera whose pictures nothing would get. The Pi keeps its
Prusa Connect token and fingerprint. To go back, set `cloud = true` and `live = true` in
`/etc/prusa-connect-camera/config.toml` and restart the service.

### When the server can't reach the Pi

The Pi can send its stills to the server instead. That takes a token, which the server ends after a
year at most. On the server, as an administrator:

1. Add the camera as a **generic** camera with no snapshot address, on its printer's Cameras tab
   or with `PUT /api/v1/cameras/<name>`.
2. Give the bot a service account of its own (`service_account:<name>`) with the **operator** role
   on that camera: `POST /api/v1/grants/device/<camera>` with
   `{"relation":"operator","subject":"service_account:<name>"}`.
3. Mint a token for that account with the **operate** scope: `POST /api/v1/auth/credentials` with
   `{"name":"…","subject":"service_account:<name>","scopes":["operate"]}`. Tokens last 90 days
   unless `expires_at` asks for up to a year. Mint them from an administrator account kept for
   this, since changing that account's password revokes every token it created.

Then on your PC:

```shell
deploy/deploy.sh add-local camera-pi-1 --url https://connect.example.org --server-camera camera-pi-1
```

It asks for the token, adds the output as a drop-in file, `conf.d/local-local.toml`, beside the
config, and waits for the first upload. `--id` names the output (default `local`), so one Pi can
send to several servers; `remove-local --id ID` takes one away. An `http://` server needs
`--insecure-http`, since the token then travels unencrypted, so keep that for a test server.
[config.local.example.toml](config.local.example.toml) shows every setting.

A server with a self-signed certificate, e.g. while waiting for a real one, works over https
when the Pi trusts that certificate: `--ca-file server.pem` copies it to the Pi, and the output
then trusts only that certificate. Fetch it with
`openssl s_client -connect <server>:443 </dev/null | openssl x509 > server.pem`, then check its
fingerprint (`openssl x509 -in server.pem -noout -fingerprint -sha256`) against the server's own
copy. `--keep-token` changes an output's settings without replacing its token. Once the server has
a certificate from a public authority, run `add-local` again without `--ca-file`.

- The server shows a picture sent to it for 5 minutes (the camera's `stale` setting), so a long
  live session blanks the thumbnail until it ends.
- Pictures go over the LAN, never over Tailscale: `add-local` refuses a Tailscale address, and the
  program warns if the server's name resolves to one.

### Live view on the self-hosted server (RTSP)

The server plays a camera's live view from an RTSP stream. The Pi serves one:

```shell
deploy/deploy.sh rtsp camera-pi-1
```

`provision-local.sh` does this and gives the server the address. By hand, set the address it
prints, for example `rtsp://10.0.0.174:8554/cam0`, as the camera's **stream address**
(`stream_url`) on the server. The server connects only while someone watches. VLC, mpv or ffmpeg can play the same address.

- One encoder serves every viewer at once: the server's, Prusa Connect's (up to two), and any
  other RTSP client such as VLC or ffmpeg. It runs at the lowest quality any of them asked for,
  so a viewer who joins with a lower setting lowers it for all, with a gap of about 1.3 s.
  It doesn't go back up until everyone has left.
- The server opens one RTSP session per person watching, and each is a copy of the video on the
  Pi's network (2.5 Mbit/s at the default 1280 wide, 12 fps). `max_sessions` (default 4) caps
  them.
- There is no password. Anyone on a private network may watch: the LAN (10.x, 172.16-31.x,
  192.168.x and their IPv6 equivalents), the Pi itself, and Tailscale's 100.64-127.x. Clients
  from public internet addresses are refused, in case the port is ever forwarded. The video
  isn't encrypted.
- RTP goes over the RTSP connection (TCP), so no UDP ports need opening.
- `remove-rtsp` turns it off.

### The Pi's camera API

Other programs, such as a Slack bot, can fetch the cameras' pictures from the Pi itself:

```shell
deploy/deploy.sh api camera-pi-1
curl -s -o green.jpg http://10.0.0.174:8555/v1/cameras/cam0/still
```

It's read-only: the camera list, the latest still (with `max_age` and `wait`), and the outputs'
status. Like RTSP it has no password, and only private networks may connect.
[docs/api.md](docs/api.md) is the full contract.

`prusa-connect-camera status` shows whether each camera is sending frames, and what each output
of the running service is doing:

```
cam0                     ok        sending frames
cam0/cloud               ok        uploading every 15s
cam0/local               retrying  request to https://connect.example.org failed: …
```

## Commands

| Command | What it does |
|---|---|
| `run` | Upload from every configured camera until stopped (what the service runs) |
| `test` | Capture one frame, send it to each output, and print what each answered |
| `status [--wait SECS]` | Show whether each camera sends frames, and what each output is doing |
| `snapshot -o file.jpg` | Capture one frame and save it locally, e.g. to check framing |
| `list-cameras` | List the cameras and sensor modes `rpicam-vid` can see |
| `fingerprint show` / `fingerprint import <value>` | Show or set a camera's fingerprint |
| `watchdog [--dry-run]` | Reboot the Pi when a camera has failed in a way only a reboot fixes (what the watchdog service runs, as root) |

All of them take `--config <path>` (default `/etc/prusa-connect-camera/config.toml`) and,
when several cameras are configured, `--camera <id>`.

## Developing without a Pi

Two settings make the full upload path work on any Linux machine:

- `token_file = "/path/to/token"` in a `[[camera]]` instead of systemd credentials.
- `source = { type = "file", path = "frame.jpg" }` to upload a fixed JPEG, or keep
  `type = "rpicam"` and point `command` at a script that writes MJPEG to stdout, such as
  `ffmpeg -re -f lavfi -i testsrc2=size=1280x720:rate=1 -f mjpeg -`.

Use a separate test camera in Prusa Connect so a real camera's fingerprint isn't taken.

## TODO

- Local `/snapshot.jpg` and `/stream.mjpg`, so PrusaLink, OctoPrint or Obico can share the camera.
- Rotation by 90 degrees for cameras mounted sideways; `rpicam-vid` only rotates by 180. An EXIF
  orientation tag may be enough, if Prusa Connect's page honours it.
- An install script or `.deb`.
- An in-process camera backend using the [`libcamera`](https://crates.io/crates/libcamera) crate.
- Find out which `/c/info` settings Prusa Connect accepts besides `name`.
- Live view: TURN over TCP and TLS (webrtc-rs relays over UDP only), for viewers behind
  firewalls that block UDP; and snapshots while someone watches.

## Acknowledgements

The Prusa Connect camera API usage follows
[nvtkaszpir/prusa-connect-camera-script](https://github.com/nvtkaszpir/prusa-connect-camera-script).
No code from it is included.
