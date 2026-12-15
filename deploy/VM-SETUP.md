# Putting MIM on the VM

One-time setup so https://chat.modestmightweb.com serves the browser client. After this, the
Deploy workflow updates the server and the page together.

```
browser ──https/wss :443──► Caddy ──┬─ /var/www/chat (the page)
                                    └─ /ws ──► chat server on 127.0.0.1:3491
terminal clients ──TLS :3490──────────────────► chat server (unchanged)
```

Run the `$` steps over SSH on the VM. The GCP and GitHub steps are in their web consoles.

## 1. Open ports 80 and 443 (GCP console)

Caddy needs 443 for the site and 80 for getting its Let's Encrypt certificate.

Compute Engine → VM instances → your VM → **Edit** → Firewalls → tick **Allow HTTP traffic**
and **Allow HTTPS traffic** → **Save**.

While you're there, check the external IP is **static**, not ephemeral (VPC network → IP addresses).
An ephemeral one changes when the VM stops, and the domain would point at nothing.

## 2. Check the domain points at the VM

```
$ curl -s https://api.ipify.org; echo        # the VM's public IP
$ getent hosts chat.modestmightweb.com       # should show the same IP
```

## 3. Install Caddy

From Caddy's own apt repository, which stays current:

```
$ sudo apt install -y debian-keyring debian-archive-keyring apt-transport-https curl
$ curl -1sLf 'https://dl.cloudsmith.io/public/caddy/stable/gpg.key' | sudo gpg --dearmor -o /usr/share/keyrings/caddy-stable-archive-keyring.gpg
$ curl -1sLf 'https://dl.cloudsmith.io/public/caddy/stable/debian.deb.txt' | sudo tee /etc/apt/sources.list.d/caddy-stable.list
$ sudo chmod o+r /usr/share/keyrings/caddy-stable-archive-keyring.gpg /etc/apt/sources.list.d/caddy-stable.list
$ sudo apt update && sudo apt install -y caddy
```

Caddy runs as its own `caddy` user and starts on boot. It uses about 30–40 MB of memory.

## 4. Give Caddy the config and a placeholder page

```
$ cd ~/chat && git pull
$ sudo mkdir -p /var/www/chat
$ echo 'MIM is on its way' | sudo tee /var/www/chat/index.html
$ sudo cp ~/chat/deploy/Caddyfile /etc/caddy/Caddyfile
$ sudo systemctl reload caddy
$ sudo journalctl -u caddy -n 30 --no-pager      # look for "certificate obtained successfully"
```

Open https://chat.modestmightweb.com and you should see the placeholder with a valid padlock.
If the certificate fails, it's almost always step 1 (port 80 closed) or step 2 (DNS).

## 5. Turn on the server's WebSocket listener and invite links

```
$ sudoedit /etc/chat/chat.env
```

Add:

```
CHAT_WEB_ADDR=127.0.0.1:3491
CHAT_WEB_URL=https://chat.modestmightweb.com
```

`127.0.0.1` keeps it reachable only through Caddy. The server takes the browser's real address
from Caddy, and only trusts that from localhost. Then `sudo systemctl restart chat` once the new
server is deployed (step 7). An older server ignores these lines.

## 6. Teach chat-deploy to install the page

The Deploy workflow now also uploads `web.tar.gz` to `~deploy/incoming/`. Add this to
`/usr/local/bin/chat-deploy`, before it restarts the service:

```sh
# the browser client: unpack next to the live page, then swap it in
if [ -f /home/deploy/incoming/web.tar.gz ]; then
    rm -rf /var/www/chat.new
    mkdir -p /var/www/chat.new
    tar -xzf /home/deploy/incoming/web.tar.gz -C /var/www/chat.new
    chmod -R a+rX /var/www/chat.new
    rm -rf /var/www/chat.old
    if [ -d /var/www/chat ]; then mv /var/www/chat /var/www/chat.old; fi
    mv /var/www/chat.new /var/www/chat
    rm /home/deploy/incoming/web.tar.gz
fi
```

Adjust `/home/deploy/incoming` if your script uses a different path. The swap means visitors never
get half a page, and `/var/www/chat.old` is there to move back if a deploy goes wrong. Caddy doesn't
need a reload for new files.

## 7. Deploy

Push, then GitHub → **Actions** → **Deploy** → **Run workflow** on `main`.

The first run takes a few minutes longer because it compiles trunk. Later runs use the cache.

## 8. Check it

```
$ sudo journalctl -u chat -n 20 --no-pager     # "websockets on 127.0.0.1:3491"
```

Then:

- Open https://chat.modestmightweb.com → **join as guest**. The server log should show
  `<your ip> (web): connected`. If it shows `127.0.0.1` instead, Caddy isn't passing the address on.
- Log in from a terminal at the same time, and check that each sees the other's messages.
- On your phone: lock it for a minute, unlock, and it should say `reconnected`.
- As an admin, `/invite` in the browser should print a link. Open it in a private window and sign up.

## When something's wrong

| You see | Likely cause |
|---|---|
| No padlock, or the site doesn't load | Ports 80/443 closed, or DNS not pointing at the VM. `journalctl -u caddy` says which |
| Page loads, login says "could not reach the server" | Chat server not listening on 3491: check `CHAT_WEB_ADDR` in `/etc/chat/chat.env` and restart |
| Every browser user shows up as `127.0.0.1` | Requests aren't coming through Caddy's `reverse_proxy` |
| Old page after a deploy | The browser's cache, reload once. Trunk gives each build new file names |
| Deploy job fails at "Build the browser client" | Look at the trunk output in the Actions log |
