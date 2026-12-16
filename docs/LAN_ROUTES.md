# Keep a private Kindred connection on the LAN

A Kindred desktop that has already learned the server's routes can keep using its
usual HTTPS name when the client changes tailnets on the same LAN. The server
must remain on its original tailnet, with Serve working. Away from that LAN,
the client still needs a reachable route. A normal browser still uses its own
DNS and network settings.

On supported desktop clients, **Settings → Network** lists each advertised
address and its latest check. When both paths work, look for **In use** on
LAN and **Ready** on Tailscale. Client and server can use different adapters.
Refresh the list after changing host configuration. If all LAN paths are
unreachable, check client network access and the existing source restrictions
before switching tailnets.

The Linux helper is optional and disabled by default. It forwards TLS unchanged
to this machine's dedicated [Tailscale Serve](https://tailscale.com/docs/reference/tailscale-cli/serve)
endpoint. The certificate and keys stay with Serve. Keep the original public
URL, Kindred sign-in and allowed origins. Never publish the plaintext backend
port on the LAN or add an IP address to the browser origin list for this feature.

## Before enabling

**LAN clients bypass tailnet access rules.** Serve sees the host as the peer.
Require Kindred authentication. Do not rely on Serve identity headers, client IP
or tailnet membership to identify these users. On a multi-account host, create
the administrator account and close public registration. Confirm that
`/identity/meta` returns `first_user: false` and `registration: false`.

* Use an isolated, trusted network. Restrict the host firewall to the selected
  LAN interfaces, dedicated TCP port and trusted source addresses. Preserve
  ordinary Tailscale traffic. Prefer reserved client addresses with /32 or /128.
  Keep guest networks, router forwards and Funnel out of this path.
* Use Linux with systemd, Python 3.11 or later, iproute2, current CA roots and a
  local Tailscale client. The service runs as an unprivileged dynamic user.
  The kernel must allow an initial device binding with `SO_BINDTODEVICE`.
  A denied binding leaves that address offline.
* On the host, verify `tailscale status --json --peers=false` and
  `tailscale serve status --json`. The selected port must exceed 1023 and
  serve only the machine's HTTPS hostname and one root proxy to
  `http://127.0.0.1:<backend_port>`. Leave unrelated services on other ports.
  The host must be able to reach its own Serve address. See
  [the private HTTPS setup](HOSTING.md#private-team-server-with-tailscale-https).
* Stop the helper **before** changing Serve, switching the server's tailnet,
  reassigning the trusted network or repurposing either port. Status checks
  are periodic. Changes between checks can affect active sessions.

## Stage and enable

1. Back up the existing Compose files, environment and firewall policy. Keep
   the same project, volumes, environment, image pin and any existing overlays.
   In a staging copy, run `python3 -B deploy/test_kindred_routes.py` and
   `systemd-analyze verify deploy/kindred-routes.service`.
2. Copy [the sample configuration](../deploy/kindred-routes.example.json) to
   a working file. Set `origin` to Kindred's exact HTTPS URL, with a port and
   no trailing slash. Set `backend_port` to the host's loopback port. Choose
   explicit `interfaces` from `ip -j address show up` and `allowed_sources`
   as private client CIDRs. The helper binds only private IPv4 and IPv6 ULA
   addresses on the named interfaces, excluding Tailscale ranges. It skips
   address families with no allowed clients.
3. Add [the Compose overlay](../deploy/compose.routes.yaml) to the same Compose
   project. For example, with only the base file in use, validate with
   `docker compose -f compose.yaml -f deploy/compose.routes.yaml config --quiet`.
   Confirm that the read-only directory mount is the only intended change to
   the service. Apply it in a maintenance window when bot work has drained.
   Keep the overlay in future updates. Verify that the updated server returns
   HTTP 200, `{"status":"ok"}` and an `x-kindred-server-id` header on
   `/health` using the normal HTTPS name.
4. With the firewall restrictions in place, install on the host. In this
   example `kindred-routes.json` is the reviewed local copy.

   ```sh
   sudo install -Dm644 deploy/kindred_routes.py /usr/local/lib/kindred/kindred_routes.py
   sudo install -Dm644 deploy/kindred-routes.service /etc/systemd/system/kindred-routes.service
   sudo install -m644 kindred-routes.json /etc/kindred-routes.json
   sudo systemctl daemon-reload
   sudo systemctl enable --now kindred-routes.service
   ```

## Verify and recover

The helper checks about every ten seconds. It validates the local Tailscale
identity, selected Serve handler and HTTPS health before accepting LAN traffic.
It checks the TLS hostname on each connection and allows up to 64 concurrent
clients. No plaintext HTTP is accepted. If checks fail, the helper withdraws
the inventory and closes LAN connections. Check `journalctl -u kindred-routes`
for errors. No listener is added for an address that fails to bind.

* Inspect `/run/kindred-routes/routes.json` on the host and inside the server
  container. Confirm the same origin, a recent Unix timestamp and expected
  LAN and Tailscale addresses. The file is atomically replaced. The directory
  remains mounted across helper restarts. It contains network metadata visible
  to local users, so keep credentials out of the file and configuration.
* From an allowed LAN client, substitute your values in
  `curl --noproxy '*' --resolve kindred.example.ts.net:9446:192.168.50.8 -i https://kindred.example.ts.net:9446/health`.
  Compare the certificate validation and server ID with the ordinary HTTPS
  endpoint. An unapproved LAN client must fail. Check the normal tailnet route
  still works. Keep TLS verification enabled throughout.
* Sign in to the updated desktop on the original route. The authenticated
  `/api/connection-routes` response should include the matching origin and
  server ID. Switch the client to a different tailnet while on the trusted LAN.
  Verify chat activity in both directions and switch back.
* The server ignores a mismatched origin or an inventory older than two
  minutes. If you already operate equivalent HTTPS routes, the optional
  `KINDRED_ROUTE_TARGETS` server environment variable accepts a JSON array of
  private socket addresses such as `["192.168.50.8:9446","[fd12::8]:9446"]`.
  Static entries come first. The combined limit is 16 unique addresses.
  Advertising an address alone creates no listener.

To roll back, run `sudo systemctl disable --now kindred-routes.service`. Confirm
the LAN port is closed and normal HTTPS still works. Remove the dedicated LAN
firewall exception. At the next safe maintenance window remove the overlay
and any static route entries, then recreate the same server service with
its original configuration. Leave the data volume and existing Serve routes intact.
