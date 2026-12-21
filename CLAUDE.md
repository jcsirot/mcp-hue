# CLAUDE.md

Guidance for Claude Code (and any contributor) working in this repository.

## Language

**Everything in this repository is written in English**: code, identifiers, comments,
doc comments, log and error messages, tool descriptions, tests, README and other docs,
commit messages, branch names, pull request titles and descriptions, and review replies.
This holds even when the conversation with the maintainer happens in another language.

## Project

`hue-mcp` is an [MCP](https://modelcontextprotocol.io) server in Rust (edition 2024)
that controls a Philips Hue bridge. It serves MCP over the Streamable HTTP transport
(`rmcp` + `axum`) at `http://127.0.0.1:8080/mcp` by default. See [README.md](README.md)
for the user-facing configuration.

Current tools: `ping`, `bridge_status`, `list_lights`, `set_light`, `list_groups` and
`set_group`. The server can serve HTTPS (certificate files or Let's Encrypt
through ACME), require a bearer token and restrict client addresses, which is
enough to use it from claude.ai. Scenes and OAuth are not implemented.

## Layout

- `src/main.rs`: entry point. Loads `.env`, sets up logging, reads the HTTP and Hue
  configurations, builds the `HueServer` and serves it with axum, over TLS when set.
- `src/http.rs`: `HttpConfig` (`HUE_MCP_BIND`, `HUE_MCP_TLS_CERT`, `HUE_MCP_TLS_KEY`,
  `HUE_MCP_ACME_*`, `HUE_MCP_TOKEN`, `HUE_MCP_ALLOWED_HOSTS`,
  `HUE_MCP_ALLOWED_CLIENTS`), which refuses a non-loopback bind without TLS, token
  and allowed hosts (ACME domains count as allowed hosts), and `protect`, which puts
  a router behind the token.
- `src/http/acme.rs`: Let's Encrypt certificates through `rustls-acme`
  (TLS-ALPN-01), driven by a background task; the cache directory must be private.
- `src/http/clients.rs`: `AllowedClients`, CIDR ranges matched against the peer
  address.
- `src/http/auth.rs`: `BearerToken` (secret, hidden from `Debug`, compared in
  constant time) and the middleware answering `401` with a `WWW-Authenticate`
  challenge.
- `src/http/tls.rs`: `Certificates` (the main rustls `ServerConfig`, plus the ACME
  challenge one), PEM loading (errors never quote the files), and `TlsListener`, an
  axum `Listener` running each handshake in its own task with a timeout. It reads
  the ClientHello first: ACME validations get the challenge certificate, then
  clients outside `AllowedClients` are dropped.
- `src/config.rs`: `Config` read from environment variables (`HUE_BRIDGE_HOST`,
  `HUE_APP_KEY`, `HUE_BRIDGE_ID`). `Config::from_lookup` takes a lookup closure so tests
  never touch the real environment. `AppKey` wraps the secret and hides it from `Debug`.
- `src/server.rs`: the MCP server (`HueServer`) and its tools, declared with the `rmcp`
  `#[tool_router]` / `#[tool]` macros. Handles a configured bridge address or one found
  through mDNS (cached, shared by all sessions, searched again when the bridge stops
  answering). Discovery and client creation are injected (`FindFn`, `ConnectFn`) so they
  can be replaced in tests. `with_client` runs a tool against the bridge, searches
  again when a discovered bridge stops answering and maps `ToolError`s to messages.
- `src/server/lights.rs`: the `list_lights` and `set_light` tools: MCP-facing types,
  validation, lookup of a light by id or name, capability checks.
- `src/server/groups.rs`: the `list_groups` and `set_group` tools: rooms, zones and the
  whole home (`all`), changed through their grouped light.
- `src/server/readback.rs`: reads the state back after a change, waiting for the
  transition within a time limit; never fails, since the change went through.
- `src/server/lookup.rs`: lookup by id or by name (case and accents ignored), shared
  by lights and groups.
- `src/hue/client.rs`: `HueClient`, the HTTPS client for the bridge, its generic
  CLIP v2 `get_resources` / `put_resource` (envelope and status handling), and `HueError`.
- `src/hue/lights.rs`: CLIP v2 light resources, the update body, and kelvin/mirek and
  `#RRGGBB`/xy conversions.
- `src/hue/groups.rs`: CLIP v2 rooms, zones, bridge home, devices and grouped lights,
  and how to find the lights of a group.
- `src/hue/tls.rs`: rustls certificate verifier trusting only the Hue root CAs embedded
  from `certs/`, optionally requiring the certificate to match a given bridge id.
- `src/hue/discovery.rs`: mDNS discovery of the `_hue._tcp.local.` service (`mdns-sd`).
- `src/hue/color_names.rs`: approximate English names for a `#RRGGBB` colour (nearest
  entry of a small table on the HSV wheel) or for a white's colour temperature.
- `src/hue/testing.rs` (test only): a fake bridge built on `wiremock` with three lights
  (colour, white ambiance, plug), a room, a zone and the home. Updates change the
  state it reports, after a delay or not at all with `fake_bridge_with`. Has helpers
  such as `received_updates`.

- `deploy/`: `hue-mcp.service` (hardened systemd unit, `DynamicUser`, state in
  `/var/lib/hue-mcp`), `hue-mcp.env.example` (template of `/etc/hue-mcp/hue-mcp.env`)
  and `install.sh` (POSIX sh, installs or updates from a release or `--from DIR`,
  checking `SHA256SUMS`).

## Commands

```bash
cargo build
cargo run
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

CI (`.github/workflows/ci.yml`, `ubuntu-latest` only) runs `fmt --check`, `clippy` with
warnings denied and `test` on every pull request and push to `main`. Run all three
before committing. Keep CI on Ubuntu runners only: do not add Windows or macOS jobs.

Releases go through Release Please (`.github/workflows/release-please.yml`,
`release-please-config.json`, `.release-please-manifest.json`): it maintains a
release pull request from the Conventional Commits on `main` (which is why pull
request titles must follow them), and merging it tags `v<version>` and creates the
GitHub release as a draft. It then calls `.github/workflows/release.yml`, which
builds static `aarch64` and `x86_64` musl binaries with `cargo zigbuild`, lints
`deploy/install.sh` with shellcheck, installs and runs the service under systemd on
the runner, attaches the files to the release and only then publishes the draft.
`release.yml` also runs on pull requests touching the build or `deploy/`. Do not
bump the version or edit `CHANGELOG.md` by hand. Keep `deploy/install.sh` POSIX sh.

## Conventions

- **Secrets**: the application key, the bearer token and the TLS private key must
  never appear in logs, error messages, `Debug` output or tool results. Keep the key
  in `AppKey` and only call `expose()` where it is actually sent to the bridge; keep
  the token in `BearerToken`. Never commit `.env`. Tests check this
  (`debug_output_never_contains_the_key`, `errors_never_contain_the_key`,
  `status_never_contains_the_key`, `debug_output_never_contains_the_token`,
  `errors_never_quote_the_key_file`); add similar tests when you add code paths
  that handle a secret.
- **Bridge trust**: the HTTP client only trusts the embedded Hue root CAs and does not
  follow redirects. Do not loosen certificate checks; a discovered bridge must present a
  certificate matching its announced id.
- **Errors**: library-style modules use `thiserror` enums (`HueError`, `DiscoveryError`);
  `main` uses `anyhow` with `.context(...)`. Messages returned to MCP clients should say
  what is wrong and what to do about it (which variable to set, what to check).
- **Tools**: tool results are structured (`Json<...>` with `JsonSchema` types). Document
  fields with doc comments, since they end up in the schema seen by clients. Tools that
  talk to the bridge return `Result<Json<T>, String>` through `HueServer::with_client`,
  so failures reach the client as tool errors with a message saying what to do. Set the
  `annotations(...)` hints (read-only, idempotent…) on each tool.
- **Tests**: unit tests live next to the code in `#[cfg(test)] mod tests`. They must not
  need real hardware or the network (point ACME at `closed_port_url()`, never at
  Let's Encrypt): use `hue::testing::fake_bridge()` and inject fakes
  instead of calling mDNS. Async tests use `#[tokio::test]`.
- **Comments**: explain why, not what. Keep them short.
- **Security default**: the server binds to loopback by default, and `HttpConfig`
  refuses any other address unless TLS, a bearer token and the allowed host names
  are all set. Keep both rules; never disable rmcp's `Host` validation.

## Git and pull requests

- Never commit directly to `main`: work on a branch (`feat/...`, `fix/...`, `docs/...`,
  `chore/...`) and open a pull request.
- Commit messages follow Conventional Commits with a scope, e.g.
  `feat(bridge): discover the bridge via mDNS`, `chore(ci): ...`, `docs: ...`.
- Pull request titles follow the same Conventional Commits format, since the title
  becomes the commit message on `main` when the pull request is squash-merged.
- Pull requests are squash-merged. Their description has a **Rationale**, a **Summary**
  of the changes and a **Tests** checklist (automated checks and, when relevant, manual
  checks against a real bridge).
- Update `README.md` in the same pull request when behaviour or configuration changes.
