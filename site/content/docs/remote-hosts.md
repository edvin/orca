---
title: Remote hosts and fleet
nav: Remote hosts
description: Install orca-daemon on a Linux server, connect to it from Orca Desktop over an SSH tunnel or HTTPS, and watch all your hosts from the Fleet page.
---

Orca Desktop can manage Docker on other machines. You install `orca-daemon` on a Linux server, add it as a remote host in the app, and switch between hosts from the titlebar. This page covers installing the daemon, reaching it securely, the Fleet page, and updating or removing the daemon.

![The Fleet page showing a card per host with status, version, CPU, memory, disk and container counts](/assets/screens/fleet.webp)

## Requirements

- A Debian or Ubuntu server on x86_64 or arm64. The installer uses apt.
- Docker on the server. The installer warns if it can't find `docker` but continues.
- SSH access to the server, or a reverse proxy on it that serves HTTPS.

## Install the daemon

Run this on the server:

```bash
curl -fsSL https://orca-desktop.com/install-daemon.sh | sudo sh
```

The script adds the Orca apt repository hosted on Cloudsmith and installs the `orca-daemon` package. The package:

- installs `orca-daemon` and the `orca` CLI to `/usr/local/bin/`
- creates a system user, `orca`, in the `docker` group, and a systemd unit, `orca-daemon.service`, that runs the daemon as that user and restarts it on failure
- makes the daemon listen on `127.0.0.1:9477`, reachable only from the server itself, set in `/etc/default/orca-daemon`
- generates an API token in `/etc/orca/config.json` with mode `600`, if that file doesn't exist yet
- enables and starts the service

The daemon speaks plain HTTP, so it doesn't listen on the network: you reach it through an [SSH tunnel](#connect-over-an-ssh-tunnel) or a [reverse proxy with TLS](#add-tls-with-a-reverse-proxy). When it finishes, the script prints the token and the tunnel command:

```text
=== Connection Details ===

Token:   <your token>

The daemon listens on 127.0.0.1:9477, on this machine only.
Connect from your computer through an SSH tunnel:

  ssh -N -L 19477:127.0.0.1:9477 YOU@server
```

### Install with apt directly

If you'd rather not pipe a script into `sh`, add the repository and install the package yourself:

```bash
curl -1sLf 'https://dl.cloudsmith.io/public/edvin/orca-apt/setup.deb.sh' | sudo bash
sudo apt install orca-daemon
```

### Check that it runs

```bash
systemctl status orca-daemon
journalctl -u orca-daemon -f
curl http://localhost:9477/api/v1/health
```

The health endpoint returns the daemon version and needs no token.

## The API token

Every API call needs the token in an `Authorization: Bearer <token>` header. On a server installed from the package, it lives in `/etc/orca/config.json` under `api_token`:

```bash
sudo grep api_token /etc/orca/config.json
```

To rotate it, change the value in that file and restart the daemon with `sudo systemctl restart orca-daemon`. Then update the host in the app. If you remove the key, the daemon generates a new token on the next start.

## Connect over an SSH tunnel

An SSH tunnel needs nothing on the server beyond SSH, and encrypts everything, token included. Run this on your computer and leave it running:

```bash
ssh -N -L 19477:127.0.0.1:9477 you@your-server
```

Then add the host in the app as `http://localhost:19477`. The local port is 19477 rather than 9477 because Orca Desktop's own daemon already uses 9477 on your computer; any free port works.

To open the tunnel with a short `ssh orca-server`, add it to `~/.ssh/config`:

```text title="~/.ssh/config"
Host orca-server
    HostName your-server.example.com
    User you
    LocalForward 19477 127.0.0.1:9477
```

The app warns, in the host form and on the **Fleet** page, about any host whose URL is `http://` to another machine: the token and everything you do there travel in plain text.

## Add TLS with a reverse proxy

To connect without a tunnel, put a reverse proxy in front of the daemon and connect over HTTPS. The daemon keeps listening on `127.0.0.1`; only the proxy faces the network. The repository has ready-made examples in `deploy/caddy-example` and `deploy/nginx-example`.

### Caddy

Caddy gets and renews a Let's Encrypt certificate on its own, and proxies WebSockets and streaming responses without extra settings. Point a DNS name at the server, open ports 80 and 443, and install Caddy (`sudo apt install caddy`):

```text title="/etc/caddy/Caddyfile"
orca.example.com {
    reverse_proxy 127.0.0.1:9477
}
```

```bash
sudo systemctl reload caddy
```

Then add the host in the app as `https://orca.example.com`.

### nginx

nginx needs WebSocket upgrade headers for terminals and port forwarding, and buffering turned off for streamed logs and builds. Get the certificate first, for example with `sudo certbot --nginx -d orca.example.com`.

```text title="/etc/nginx/sites-available/orca-daemon.conf"
server {
    listen 443 ssl http2;
    server_name orca.example.com;

    ssl_certificate /etc/letsencrypt/live/orca.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/orca.example.com/privkey.pem;

    location / {
        proxy_pass http://127.0.0.1:9477;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;

        # WebSocket support (for terminal)
        proxy_http_version 1.1;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection "upgrade";

        # SSE support (for logs, build streaming)
        proxy_buffering off;
        proxy_cache off;
    }
}
```

```bash
sudo ln -s /etc/nginx/sites-available/orca-daemon.conf /etc/nginx/sites-enabled/
sudo nginx -t && sudo systemctl reload nginx
```

> [!NOTE]
> WebSocket connections, such as terminals and port forwards, pass the token as a `token` query parameter, so it can show up in proxy access logs. Restrict who can read those logs, or turn off access logging for the daemon's site.

## Listen address

The unit reads `/etc/default/orca-daemon`, which the package writes once and leaves alone on upgrades:

```bash title="/etc/default/orca-daemon"
ORCA_BIND=127.0.0.1
#ORCA_PORT=9477
```

`ORCA_BIND=0.0.0.0` listens on every interface, for a LAN or a VPN you trust. The API is then plain HTTP on the network, and the daemon logs a warning that it's network-accessible. Restart after a change:

```bash
sudo systemctl restart orca-daemon
```

The unit passes these to the daemon's flags, which you can also use when you run `orca-daemon` yourself:

| Flag | Default | Purpose |
|---|---|---|
| `--bind <ADDR>` | `127.0.0.1` | Address to listen on in TCP mode: an IPv4 or IPv6 address (`::1`, `::`), or `localhost`. |
| `--port <PORT>` | `9477` | TCP port. |
| `--socket <PATH>` | none | Listen on a Unix socket instead of TCP. `auto` uses `$XDG_RUNTIME_DIR/orca-daemon.sock`. |

## Run as the orca user

The daemon needs Docker's socket and nothing else that requires root, so the package runs it as `orca`, a system user in the `docker` group. Its home is `/var/lib/orca`, where it keeps its data (`.config/orca` and `.local/share/orca`), and it owns `/etc/orca`. The unit also sets `NoNewPrivileges`, `ProtectSystem=full` and `PrivateTmp`.

What this changes for you:

- Project folders you deploy from must be readable by `orca`, and writable if you change a stack's Orca settings from the app. A folder in your home directory usually isn't; a folder under `/srv` owned by `orca` is.
- A `docker login` you ran as root or as yourself doesn't apply to it. Add the registry under **Settings** > **Registries** in the app, or log in as `orca`: `sudo -u orca -H docker login <registry>`.
- Kubernetes: the daemon can't install or start k3s itself without root. Install k3s yourself, and make its kubeconfig, `/etc/rancher/k3s/k3s.yaml`, readable by `orca`.
- Membership in `docker` still lets the daemon start any container, so the token is as powerful as root on that server. Keep it as safe as an SSH key.

A server with no `docker` group when the package is installed, such as one that runs Podman, keeps running the daemon as root.

## Upgrade from an earlier version

Versions up to 0.74.6 ran the daemon as root, listening on `0.0.0.0`. An upgrade keeps both, so a host you already connect to over the network keeps working: on its first upgrade the package writes `ORCA_BIND=0.0.0.0` to `/etc/default/orca-daemon` and keeps root with a drop-in, `/etc/systemd/system/orca-daemon.service.d/run-as-root.conf`. The token in `/etc/orca/config.json` stays the same.

To listen on localhost only, set up an [SSH tunnel](#connect-over-an-ssh-tunnel) or a [reverse proxy](#add-tls-with-a-reverse-proxy) first, then:

```bash
sudo sed -i 's/^ORCA_BIND=.*/ORCA_BIND=127.0.0.1/' /etc/default/orca-daemon
sudo systemctl restart orca-daemon
```

and change the host's URL in the app to the tunnel's or the proxy's.

To run as the `orca` user, remove the drop-in and let the package set the user up. It creates the user, adds it to `docker`, hands `/etc/orca` to it and restarts the daemon with the same token:

```bash
sudo rm /etc/systemd/system/orca-daemon.service.d/run-as-root.conf
sudo dpkg-reconfigure orca-daemon
```

Check the list in [Run as the orca user](#run-as-the-orca-user) before you do: a stack deployed from a folder under `/root` can't be read by `orca`, and registry logins made as root don't carry over. If the root daemon kept anything in its own home, `/root/.config/orca` or `/root/.local/share/orca`, copy it over before the reconfigure:

```bash
sudo mkdir -p /var/lib/orca/.config /var/lib/orca/.local/share
sudo cp -a /root/.config/orca /var/lib/orca/.config/ 2>/dev/null
sudo cp -a /root/.local/share/orca /var/lib/orca/.local/share/ 2>/dev/null
```

The reconfigure hands `/var/lib/orca` to `orca`.

## Add the host in Orca Desktop

1. Open **Settings** and select the **Remote hosts** tab.
2. Click **Add host**. The form is titled **Add remote host**.
3. Fill in the form:
   - **Display name**: how the host appears in the app, for example `Production Server`.
   - **Daemon URL**: `http://localhost:19477` through an SSH tunnel, or `https://orca.example.com` through a reverse proxy. A trailing `/api/v1` is optional. An `http://` URL to another machine shows a warning that the connection isn't encrypted.
   - **API Token**: the token from `/etc/orca/config.json`.
   - **Verify TLS certificate**: on by default for `https://` URLs. Turn it off only for a self-signed certificate.
   - **Tags**: optional, comma-separated, for example `production, eu-west`.
4. Click **Test connection**. Orca checks that the daemon answers and that the token is accepted.
5. Click **Save**.

Hosts are saved in the desktop app's own config file, together with their tokens. To change or remove one, use **Edit host** or **Remove host** in the **Actions** column.

## Switch hosts

The host selector sits in the titlebar and shows the name of the active host. Open it to choose **Local** or any remote host, or **Manage hosts...** to go to the **Remote hosts** tab.

Orca shows one host at a time. After you switch, every page, from containers to Kubernetes and settings such as [push to deploy](/docs/auto-deploy/) rules, talks to the selected daemon.

A few things work differently on a remote host, because its folders aren't on your computer. [Open a project folder](/docs/stacks/#open-a-project-folder) asks you to type the folder's path on the server instead of picking it, and the buttons that open a stack's folder in your editor, terminal or file manager are hidden.

## Fleet page

**Fleet** appears in the sidebar, under **Platform**, once you've added a remote host. It shows a card for each host, with the local daemon first. Each card shows:

- online or offline status, and how long ago an offline host was last seen
- the daemon version, and a note if Docker is disconnected
- operating system and architecture, CPU count and memory
- disk usage, which turns yellow above 75% and red above 90%
- running and total containers, and the number of images

The page checks every host again every 30 seconds. Click **Test all** to check now, or click a card to switch to that host and open its dashboard.

If hosts run different daemon versions, the page shows a **Version mismatch detected** banner.

### Tags

Tags come from the **Tags** field on each host. On the Fleet page, click a tag pill to show only hosts with that tag, and **All** to clear the filter.

### Compare and remove hosts

Click **Select** to pick hosts. With exactly two selected, **Compare** opens a side-by-side view of their resources, containers and images, and marks the items only one host has. **Remove selected** removes the hosts from the app. It doesn't stop or uninstall the remote daemons.

## Update the daemon

The daemon is a normal apt package:

```bash
sudo apt update && sudo apt upgrade orca-daemon
```

Running the install script again also works. Upgrades keep `/etc/orca/config.json`, so the token doesn't change, keep `/etc/default/orca-daemon` and the user the daemon runs as, and restart the service.

## Uninstall

```bash
curl -fsSL https://orca-desktop.com/uninstall-daemon.sh | sudo sh
```

The script removes the `orca-daemon` package, which stops and disables the service, and removes the Orca apt repository and its signing key. If the daemon was installed by hand instead, it stops the service and deletes the unit file and the binaries in `/usr/local/bin/`.

It keeps `/etc/orca/`, `/etc/default/orca-daemon`, `/var/lib/orca` and the `orca` user. Delete them yourself if you don't need the token and settings any more:

```bash
sudo rm -rf /etc/orca /etc/default/orca-daemon /var/lib/orca
sudo userdel orca
```

## Troubleshooting

- **Test connection fails**: run `curl http://localhost:9477/api/v1/health` on the server. If that answers, check the tunnel (is `ssh -L` still running?) or the proxy.
- **Connected to daemon v…, but authentication failed**: the token in the app doesn't match `api_token` in `/etc/orca/config.json`.
- **Daemon won't start**: read `journalctl -u orca-daemon -e --no-pager`. Common causes are Docker not running or port 9477 already in use (`sudo ss -tlnp | grep 9477`).
- **Permission denied on a project folder or on Docker**: the daemon runs as `orca`. Check that `id orca` lists `docker`, and that `orca` can read the folder: `sudo -u orca ls /path/to/project`.

## Related

- [Security and privacy](/docs/security/)
- [Push to deploy](/docs/auto-deploy/)
