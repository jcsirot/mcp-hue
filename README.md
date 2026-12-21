# hue-mcp

An [MCP](https://modelcontextprotocol.io) server written in Rust to control a Philips Hue bridge.

## Status

The server connects to the Hue bridge and controls its lights. It exposes these tools
over the Streamable HTTP transport:

| Tool | Purpose |
| --- | --- |
| `ping` | Checks that the MCP server is responding. |
| `bridge_status` | Diagnoses the connection to the bridge: reachable, where the address came from, key accepted, name, model, id and version. |
| `list_lights` | Lists the lights with their id, name and state (on/off, brightness, colour temperature, colour as CIE xy, as `#RRGGBB` and as an approximate name such as `orange` or `warm white`) and what each one supports. |
| `set_light` | Changes one light, given by id or name: on/off, brightness, colour temperature in kelvin or colour as `#RRGGBB`, with an optional transition. |
| `list_groups` | Lists `All lights` (every light), then the rooms and zones, with whether their lights are on, their average brightness and the lights they contain. |
| `set_group` | Changes every light of a room, a zone or the whole home (`all`) at once, with the same settings as `set_light`. |

The MCP server can serve HTTPS, with its own certificate or one it gets from
Let's Encrypt, and require a bearer token, so that it can be used from the local
network or from claude.ai (see [Exposing the server](#exposing-the-server)).
Scenes are not supported yet.

### Light control

`set_light` checks what the light supports before sending anything: a white bulb
refuses a colour, a plug refuses a brightness. Colour temperatures are clamped to
the light's range, and the value actually applied is returned. Setting a
brightness, colour or colour temperature also turns the light on, unless `on` is
set to `false`. Colours only set the hue; the intensity comes from `brightness`.

### Rooms, zones and the whole home

`set_group` sends a single command to the bridge for the whole group, so every
light changes at the same time. A setting is refused only when no light of the
group supports it; lights that cannot follow part of it (a plug given a colour)
apply what they can and are listed in `lights_partly_changed`. Colour temperatures
are clamped to the widest range of the group, then each light to its own. Rooms
and zones are found by id or by name, ignoring case and accents; `all` (or
`All lights`) names every light, unless a room or zone is called that. A name
shared by several rooms or zones is refused, with their ids, rather than guessed.

## Configuration

Settings are read from environment variables. A `.env` file at the repository root
is loaded if present; real environment variables take precedence.

| Variable | Default | Purpose |
| --- | --- | --- |
| `HUE_BRIDGE_HOST` | — | Bridge address (`ip` or `ip:port`). When unset, the bridge is looked up through mDNS. |
| `HUE_APP_KEY` | — | Hue application key. Secret: do not commit it. |
| `HUE_BRIDGE_ID` | — | Bridge id (e.g. `ecb5fafffe13af9c`). When set, the bridge certificate must match it, and mDNS discovery only keeps that bridge. |
| `HUE_MCP_BIND` | `127.0.0.1:8080` | Listen address of the MCP server (`ip:port`). |
| `HUE_MCP_TLS_CERT` | — | PEM file with the server certificate chain. Set with `HUE_MCP_TLS_KEY` to serve HTTPS. |
| `HUE_MCP_TLS_KEY` | — | PEM file with the server private key. |
| `HUE_MCP_TOKEN` | — | Bearer token clients must send: at least 32 printable ASCII characters, no spaces. Secret: do not commit it. |
| `HUE_MCP_ALLOWED_HOSTS` | — | Host names clients use to reach the server, comma-separated (e.g. `hue.lan,192.168.1.20`). `localhost`, `127.0.0.1` and `::1` are always accepted, and so are the `HUE_MCP_ACME_DOMAIN` names. |
| `HUE_MCP_ACME_DOMAIN` | — | Domain names to get a Let's Encrypt certificate for, comma-separated. Replaces `HUE_MCP_TLS_CERT` / `HUE_MCP_TLS_KEY`. |
| `HUE_MCP_ACME_CACHE` | — | Directory keeping the ACME account and the certificate across restarts. Required with `HUE_MCP_ACME_DOMAIN`; created with mode `700`, and refused if other users can read it. |
| `HUE_MCP_ACME_CONTACT` | — | E-mail address given to Let's Encrypt. |
| `HUE_MCP_ACME_STAGING` | `false` | `true` to use the Let's Encrypt staging environment while trying things out (its certificates are not trusted). |
| `HUE_MCP_ALLOWED_CLIENTS` | — | Addresses or CIDR ranges allowed to connect over HTTPS, comma-separated (e.g. `192.168.1.0/24`). Everyone when unset. |
| `RUST_LOG` | `info` | Log level. |

Without `HUE_APP_KEY`, the server still starts; `bridge_status` then reports that
the key is missing.

### Exposing the server

On a loopback address the server can run as is. To listen on another address,
such as `0.0.0.0:8443` on a home server, TLS, a token and the allowed host names
are required: the server refuses to start otherwise.

1. Create a token:

   ```bash
   openssl rand -base64 32
   ```

2. Create a certificate for the name and address clients will use. For the local
   network, a self-signed one does (replace the name and address):

   ```bash
   openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 \
     -pkeyopt ec_param_enc:named_curve -nodes -days 825 \
     -keyout key.pem -out cert.pem -subj "/CN=hue.lan" \
     -addext "subjectAltName=DNS:hue.lan,IP:192.168.1.20"
   ```

   Keep `key.pem` readable by the server's user only (`chmod 600 key.pem`). The
   `named_curve` option matters with the LibreSSL `openssl` of macOS, which
   otherwise writes a key the server cannot read.

3. Set the variables:

   ```bash
   HUE_MCP_BIND=0.0.0.0:8443
   HUE_MCP_TLS_CERT=/path/to/cert.pem
   HUE_MCP_TLS_KEY=/path/to/key.pem
   HUE_MCP_TOKEN=<the token>
   HUE_MCP_ALLOWED_HOSTS=hue.lan,192.168.1.20
   ```

4. Configure the client with the URL and the token, for example with Claude Code:

   ```bash
   claude mcp add --transport http hue https://hue.lan:8443/mcp --header "Authorization: Bearer <the token>"
   ```

   A self-signed certificate must be trusted by the client. For Node.js-based
   clients such as Claude Code, point `NODE_EXTRA_CA_CERTS` at `cert.pem`.

Requests without the right token get a `401`. Requests whose `Host` header is not
in the allowed list are rejected, which protects against DNS rebinding. The token
is never written to the logs.

### Using it from claude.ai

claude.ai (web, desktop and mobile apps) calls MCP servers from Anthropic's
servers, so the server must be reachable from the Internet over HTTPS, with a
certificate from a public authority. The server can get one from Let's Encrypt
by itself.

1. Point a domain name at your public IPv4 address with a DNS `A` record (e.g.
   `hue.example.org`). Leave out any `AAAA` record unless IPv6 reaches the server.
2. Forward the public TCP port 443 of the router to the server's port (e.g.
   `8443`). Let's Encrypt checks the domain on port 443 (TLS-ALPN-01 challenge),
   and the server answers that check itself.
3. Set the variables (no certificate files):

   ```bash
   HUE_MCP_BIND=0.0.0.0:8443
   HUE_MCP_ACME_DOMAIN=hue.example.org
   HUE_MCP_ACME_CONTACT=you@example.org
   HUE_MCP_ACME_CACHE=/var/lib/hue-mcp/acme
   HUE_MCP_TOKEN=<the token>
   ```

   Try it first with `HUE_MCP_ACME_STAGING=true`, then remove it once the logs show
   `DeployedNewCert`: Let's Encrypt limits how many real certificates a domain can
   get per week. Switching back to production gets a new certificate; delete the
   cache to start from scratch. The certificate is renewed while the server runs.
   Until a certificate is obtained, HTTPS connections fail. A failed attempt is
   retried after a delay that doubles each time (up to about 18 hours), so restart
   the server after fixing the DNS record or the port forward.
4. In claude.ai, add a custom connector with the URL `https://hue.example.org/mcp`
   and a request header `Authorization` set to `Bearer <the token>`.

To narrow who can even try a token, set `HUE_MCP_ALLOWED_CLIENTS` to the ranges
that need the server: the [outbound IP addresses of Anthropic](https://platform.claude.com/docs/en/api/ip-addresses#outbound-ip-addresses)
and your local network, for example. Other connections are dropped right after
the TLS greeting. Let's Encrypt validations are still answered, as Let's Encrypt
does not publish the addresses it checks from.

### Bridge discovery

When `HUE_BRIDGE_HOST` is not set, the server looks for the `_hue._tcp` service
through mDNS on the first tool call, for at most 3 seconds. The address it finds is
remembered; if the bridge stops responding, a new search is started. If several
bridges answer, `bridge_status` lists them: set `HUE_BRIDGE_ID` to pick one.

The bridge certificate must match the announced id, so a device pretending to be a
bridge is rejected.

mDNS relies on multicast, which does not always go through a VPN or a virtual
machine's network. If discovery fails, set `HUE_BRIDGE_HOST` (a fixed address,
reserved in the router's DHCP settings, is then preferable).

### Creating an application key

1. Press the round button on the bridge.
2. Within 30 seconds, send the following request (replace the bridge address):

```bash
curl -k -X POST https://192.168.1.7/api -d '{"devicetype":"hue-mcp#server","generateclientkey":true}'
```

3. The response holds the key in the `username` field: put it in `HUE_APP_KEY`.

If the response is `link button not pressed`, the delay has expired: try again.
The `-k` option is needed because `curl` does not know the private certificate
authority of Hue bridges; the server, on the other hand, does verify the
certificate (see below).

### Security of the bridge connection

The server talks to the bridge over HTTPS and only accepts certificates issued by
the Hue root authorities embedded in [certs/](certs). Setting `HUE_BRIDGE_ID`
further restricts the connection to that specific bridge. The application key is
never written to the logs nor returned by the tools.

## Running

```bash
cargo run
```

The server listens on `http://127.0.0.1:8080/mcp` (or `https://` when TLS is set).

## Development

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

These three commands are run by the GitHub Actions CI (Ubuntu) on every pull request
and every push to `main`.

The tests use a local fake bridge and do not need any hardware.

## License

Distributed under the [GNU GPL v3](LICENSE) or later.
