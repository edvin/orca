# Remote Management

Orca can manage Docker containers on remote Linux servers via the Orca daemon (`orca-daemon`). The daemon exposes a REST API that Orca Desktop connects to, giving you a single interface to manage containers across all your servers.

The daemon speaks plain HTTP, so by default it listens on the server's `127.0.0.1:9477` only. You reach it through an SSH tunnel, or through a reverse proxy that adds TLS.

## Prerequisites

- A Debian or Ubuntu server (Ubuntu 22.04+, Debian 12+): the installer uses apt. On other distributions, run the `orca-daemon` binary from the release page yourself.
- Docker installed on the remote server
- SSH access to the server, or a reverse proxy on it that serves HTTPS

## Quick Start

Run this on your remote server:

```bash
curl -fsSL https://orca-desktop.com/install-daemon.sh | sudo sh
```

The installer will:

1. Add Orca's apt repository and install the `orca-daemon` package
2. Create the system user `orca`, in the `docker` group, that runs the daemon
3. Generate an API token in `/etc/orca/config.json`
4. Install and start the systemd service, listening on `127.0.0.1:9477`
5. Print the token and the SSH tunnel command

Save the displayed API token -- you will need it to connect from Orca Desktop.

## Connecting from Orca Desktop

### Option A: SSH tunnel

No TLS setup needed. Run this on your computer and leave it running:

```bash
ssh -N -L 19477:127.0.0.1:9477 user@your-server
```

Then add the host in Orca Desktop as `http://localhost:19477`. The local port is 19477 because Orca Desktop's own daemon already uses 9477 on your computer.

For a persistent tunnel, add to your `~/.ssh/config` and run `ssh -N orca-server`:

```
Host orca-server
    HostName your-server.example.com
    User your-user
    LocalForward 19477 127.0.0.1:9477
```

### Option B: Caddy (automatic TLS)

Caddy obtains and renews certificates automatically via Let's Encrypt. Point a DNS name at the server and open ports 80 and 443.

```bash
sudo apt install caddy
```

`/etc/caddy/Caddyfile`:

```
orca.example.com {
    reverse_proxy 127.0.0.1:9477
}
```

```bash
sudo systemctl reload caddy
```

Then connect from Orca Desktop using `https://orca.example.com`.

### Option C: Nginx with Let's Encrypt

```bash
sudo apt install nginx certbot python3-certbot-nginx
sudo certbot --nginx -d orca.example.com
```

Create `/etc/nginx/sites-available/orca-daemon.conf`:

```nginx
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

### Adding the host

1. Open Orca Desktop
2. Go to **Settings** then **Remote hosts** then **Add host**
3. Enter the URL: `http://localhost:19477` (tunnel) or `https://orca.example.com` (proxy)
4. Paste the API token (`sudo grep api_token /etc/orca/config.json` on the server)
5. Click **Test connection**, then **Save**

Orca Desktop warns about a host whose URL is `http://` to another machine: the token and everything you do travel in plain text.

## Listen address

`/etc/default/orca-daemon` sets the address and port. The package writes it once and keeps it on upgrades:

```bash
ORCA_BIND=127.0.0.1
#ORCA_PORT=9477
```

`ORCA_BIND=0.0.0.0` listens on every interface in plain HTTP, for a LAN or VPN you trust. Restart after a change: `sudo systemctl restart orca-daemon`.

## The orca user

The package runs the daemon as `orca`, a system user in the `docker` group, with its home and data in `/var/lib/orca` and its token in `/etc/orca` (owned by `orca`). The unit sets `NoNewPrivileges=true`, `ProtectSystem=full` and `PrivateTmp=true`.

- Project folders you deploy from must be readable by `orca` (and writable to change their Orca settings from the app).
- `docker login` as another user doesn't apply. Add registries in the app, or `sudo -u orca -H docker login <registry>`.
- Kubernetes: the daemon can't install or start k3s without root. Install k3s yourself and make `/etc/rancher/k3s/k3s.yaml` readable by `orca`.
- A server with no `docker` group at install time (Podman) keeps running the daemon as root.

## Upgrading from 0.74.6 or earlier

Earlier versions ran as root on `0.0.0.0`. `apt upgrade` keeps that, so existing remote hosts keep working: the first upgrade writes `ORCA_BIND=0.0.0.0` to `/etc/default/orca-daemon` and the drop-in `/etc/systemd/system/orca-daemon.service.d/run-as-root.conf`. The token doesn't change.

To listen on localhost only, set up the tunnel or proxy, then:

```bash
sudo sed -i 's/^ORCA_BIND=.*/ORCA_BIND=127.0.0.1/' /etc/default/orca-daemon
sudo systemctl restart orca-daemon
```

To run as the `orca` user (check the list above first):

```bash
sudo rm /etc/systemd/system/orca-daemon.service.d/run-as-root.conf
sudo dpkg-reconfigure orca-daemon
```

`dpkg-reconfigure` creates the user, adds it to `docker`, hands `/etc/orca` and `/var/lib/orca` to it, and restarts the daemon with the same token.

## Manual Installation

### Download the binary

```bash
# x86_64
sudo curl -fsSL -o /usr/local/bin/orca-daemon \
  https://github.com/edvin/orca/releases/latest/download/orca-daemon-linux-x86_64

# aarch64 / ARM64
sudo curl -fsSL -o /usr/local/bin/orca-daemon \
  https://github.com/edvin/orca/releases/latest/download/orca-daemon-linux-aarch64

sudo chmod +x /usr/local/bin/orca-daemon
```

The binary is statically linked, so it runs on any Linux distribution regardless of its glibc version, including RHEL/Rocky 8.

### Create the user and config

```bash
sudo useradd --system --user-group --home-dir /var/lib/orca --no-create-home \
  --shell /usr/sbin/nologin orca
sudo usermod -a -G docker orca
sudo install -d -o orca -g orca -m 700 /etc/orca
TOKEN=$(openssl rand -hex 32)
printf '{\n  "api_token": "%s"\n}\n' "$TOKEN" | sudo install -o orca -g orca -m 600 /dev/stdin /etc/orca/config.json
echo "Your API token: $TOKEN"
```

### Install the systemd service

```bash
sudo cp deploy/orca-daemon.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now orca-daemon
```

The unit listens on `127.0.0.1`; to change that, create `/etc/default/orca-daemon` as above.

### Verify

```bash
systemctl status orca-daemon
journalctl -u orca-daemon -f
curl http://localhost:9477/api/v1/health
```

## Firewall Configuration

Port 9477 doesn't need to be open: the daemon listens on localhost. With a reverse proxy, open only 80 and 443:

```bash
# UFW (Ubuntu/Debian)
sudo ufw allow 80/tcp
sudo ufw allow 443/tcp

# firewalld (Fedora)
sudo firewall-cmd --permanent --add-service=http
sudo firewall-cmd --permanent --add-service=https
sudo firewall-cmd --reload
```

Only if you set `ORCA_BIND=0.0.0.0` on a network you trust (LAN or VPN), open 9477 to it:

```bash
# UFW
sudo ufw allow from 10.0.0.0/8 to any port 9477 proto tcp
```

## Updating the Daemon

```bash
sudo apt update && sudo apt upgrade orca-daemon
```

Or re-run the install script -- it preserves your existing config, API token, listen address and user:

```bash
curl -fsSL https://orca-desktop.com/install-daemon.sh | sudo sh
```

For a binary installed by hand, download the new version over `/usr/local/bin/orca-daemon` and `sudo systemctl restart orca-daemon`.

## Uninstalling

```bash
curl -fsSL https://orca-desktop.com/uninstall-daemon.sh | sudo sh
```

Or manually, if you installed with the script above:

```bash
sudo apt-get remove orca-daemon
sudo rm /etc/apt/sources.list.d/edvin-orca-apt.list
# Optionally remove config, settings, data and the user:
# sudo rm -rf /etc/orca /etc/default/orca-daemon /var/lib/orca && sudo userdel orca
```

If you installed the standalone binary by hand:

```bash
sudo systemctl stop orca-daemon
sudo systemctl disable orca-daemon
sudo rm /etc/systemd/system/orca-daemon.service
sudo systemctl daemon-reload
sudo rm /usr/local/bin/orca-daemon
# Optionally remove config, data and the user:
# sudo rm -rf /etc/orca /var/lib/orca && sudo userdel orca
```

## Troubleshooting

### Daemon won't start

Check the logs:

```bash
journalctl -u orca-daemon -e --no-pager
```

Common causes:
- Docker is not installed or not running: `sudo systemctl start docker`
- Port 9477 already in use: `sudo ss -tlnp | grep 9477`
- Binary is not executable: `sudo chmod +x /usr/local/bin/orca-daemon`
- `orca` can't read its config: `sudo chown -R orca:orca /etc/orca`

### Cannot connect from Orca Desktop

- Verify the daemon is running: `systemctl status orca-daemon`
- Test locally on the server: `curl http://localhost:9477/api/v1/health`
- Check that the SSH tunnel is still running, or that the proxy is
- Ensure you are using the correct API token from `/etc/orca/config.json`

### Permission denied errors

The daemon runs as `orca` and reaches Docker through the `docker` group:

```bash
id orca                        # should list docker
ls -la /var/run/docker.sock    # should show: srw-rw---- root docker
sudo -u orca ls /path/to/project
```

A change to `orca`'s groups needs `sudo systemctl restart orca-daemon`.

### High CPU or memory usage

Increase the log level for debugging, then revert:

```bash
sudo systemctl edit orca-daemon
# Add: Environment=RUST_LOG=debug
sudo systemctl restart orca-daemon
# After debugging:
sudo rm /etc/systemd/system/orca-daemon.service.d/override.conf
sudo systemctl daemon-reload
sudo systemctl restart orca-daemon
```

Don't use `systemctl revert` here: on an upgraded install it also removes `run-as-root.conf`.

## Security Considerations

- **Keep the API off the network.** The default `127.0.0.1` with an SSH tunnel or a TLS proxy keeps the token encrypted in transit.
- **The token is as powerful as root.** Membership in `docker` lets the daemon start any container, so anyone with the token controls the server. Guard it like an SSH key.
- **Rotate API tokens periodically.** Edit `/etc/orca/config.json` and restart the daemon.
- **Keep the daemon updated** to receive security patches.
- **Audit access.** Check daemon logs for unauthorized connection attempts: `journalctl -u orca-daemon | grep -i auth`.
