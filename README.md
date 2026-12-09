# in-lan

English | [简体中文](README.zh-CN.md)

A tiny HTTP/HTTPS reachability probe intended for deployment on a private LAN. Every authorized request, regardless of method or URL path (unless restricted), receives `200 OK` with the body `ok`.

Unauthorized requests receive an empty `404 Not Found` response. The service does not return an error message or a server banner.

## Features

- **One port, two protocols.** The same port answers `http://` and `https://`. The server looks at the first byte of each connection: a TLS handshake goes to HTTPS, anything else to plain HTTP. Both return the same responses; HTTP is not redirected.
- **Bring your own certificate, or get a self-signed one.** Without a certificate, a 10-year self-signed ECDSA P-256 certificate is created on first start and reused afterwards.
- **No log files.** The access log goes to stdout only (method, path and status; never the query string, which may contain the token). The provided `compose.yaml` sets the Docker log driver to `none`, so nothing is written to disk.

## Configuration

| Environment variable | Default | Description |
| --- | --- | --- |
| `PORT` | `8080` | Listen port for both HTTP and HTTPS |
| `PATHNAME` | empty | Optional exact URL path restriction, for example `/health` |
| `TOKEN` | empty | Optional token required in the `token` query parameter |
| `TLS_CERT_FILE` | `/data/cert.pem` | PEM certificate (may include the full chain) |
| `TLS_KEY_FILE` | `/data/key.pem` | PEM private key (PKCS#8, PKCS#1/RSA or SEC1/EC) |
| `CORS_ORIGIN` | `*` | Origins allowed to read responses from a browser; see [CORS](#cors-browser-access) |

Path and token:

- Empty `PATHNAME`: any request path is accepted.
- Non-empty `PATHNAME`: the request path must match exactly.
- Empty `TOKEN`: authentication is disabled.
- Non-empty `TOKEN`: exactly one `token` query parameter must match.
- If either configured check fails, the response is an empty `404`.
- The token comparison uses a constant-time byte comparison.

Connections that send nothing (or no complete request headers) within 10 seconds are closed.

## HTTPS certificate

The certificate is chosen at startup:

| Situation | Result |
| --- | --- |
| `/data/cert.pem` and `/data/key.pem` both exist | They are used |
| Neither exists | A self-signed pair is created there and reused on later starts |
| Neither exists and `/data` is not writable | An in-memory self-signed certificate is used (it changes on every restart) and a warning is printed |
| Only one of the two exists | Startup fails |
| `TLS_CERT_FILE` and `TLS_KEY_FILE` both set | Those files are used; startup fails if they cannot be read |
| Only one of the two variables set | Startup fails |

- The self-signed certificate is valid for 10 years, with `CN=in-lan` and SANs `localhost`, `127.0.0.1` and `in-lan`. Clients must skip verification (`curl -k`) or trust that certificate explicitly.
- Generated files are written with mode `0644` so they are easy to copy or replace on a NAS.
- **Use your own certificate:** put it in the mounted directory as `cert.pem` and `key.pem` (or point the two variables at other files), then restart the container. Certificates are read only at startup.
- **Renew the self-signed certificate:** delete both files and restart.

## CORS (browser access)

Web pages on other origins can call the probe with `fetch` and read the result. `CORS_ORIGIN` controls which origins are allowed:

| `CORS_ORIGIN` | Result |
| --- | --- |
| not set (default) or `*` | Every origin: `Access-Control-Allow-Origin: *` |
| `https://a.example,http://192.168.1.10:3000` | Only the listed origins; the request's `Origin` is echoed back with `Vary: Origin` |
| empty (`CORS_ORIGIN=`) | CORS is off and no CORS headers are sent |

- An empty value turns CORS off. This is the opposite of `PATHNAME` and `TOKEN`, where empty means "no restriction".
- Each entry must be an `http` or `https` origin (`scheme://host[:port]`) with no path, query or user info. One trailing `/` is allowed. Entries are normalized (lowercase, default port removed) and matched exactly. Wildcard subdomains and `null` are not supported, and `*` cannot be mixed with other entries. An invalid value stops startup.
- CORS headers are added only when the request has an `Origin` header, so `curl` and other non-browser clients see the same responses as before.
- The `404` for a failed path or token check also carries the CORS headers, so the calling page can tell a wrong token apart from an unreachable service. The body stays empty.
- Credentials (cookies, HTTP auth) are not supported: `Access-Control-Allow-Credentials` is never sent. Put the token in the URL as usual.
- Preflight (`OPTIONS` with `Origin` and `Access-Control-Request-Method`): the path and token are checked first, and a failure returns the empty `404`. On success the response is `204` with an empty body. The requested method and headers are echoed in `Access-Control-Allow-Methods` and `Access-Control-Allow-Headers`, `Access-Control-Max-Age` is `7200`, and `Access-Control-Allow-Private-Network: true` is added when the browser asks for it.

Example from a page on another origin:

```js
const res = await fetch("https://192.168.1.20:8080/health?token=...");
console.log(res.status, await res.text()); // 200 "ok"
```

Browser notes for calling a LAN address:

- **Mixed content.** An `https://` page cannot call an `http://` address. Use `https://` for the probe, too.
- **Self-signed certificate.** A browser `fetch` cannot skip certificate checks. Either install your own trusted certificate, or open the probe URL once in the same browser and accept the warning (this has to be repeated per browser and profile).
- **Local network permission.** Recent Chrome versions ask the user before a public website can reach a private-network address. The user has to allow it once for the calling site.

## Run locally

Install Rust, then:

```sh
cargo test
cargo run
```

Locally the default `/data` usually does not exist, so an in-memory certificate is used. Try it:

```sh
curl -i  http://127.0.0.1:8080/anything
curl -ik https://127.0.0.1:8080/anything
```

## Build and run with Docker

Build the image:

```sh
docker build -t in-lan:local .
```

Run with defaults, keeping the certificate in `./data`:

```sh
docker run -d --name in-lan --restart unless-stopped \
  -p 8080:8080 \
  -v ./data:/data \
  in-lan:local
```

Run with a path and token:

```sh
docker run -d --name in-lan --restart unless-stopped \
  -p 8080:8080 \
  -v ./data:/data \
  -e PATHNAME=/health \
  -e TOKEN='replace-with-a-long-random-value' \
  in-lan:local
```

Verify:

```sh
curl -i  'http://127.0.0.1:8080/health?token=replace-with-a-long-random-value'
curl -ik 'https://127.0.0.1:8080/health?token=replace-with-a-long-random-value'
curl -i  'http://127.0.0.1:8080/health?token=wrong'
```

`docker run` uses Docker's default `json-file` log driver, which stores the access log on the host. Add `--log-driver none` to avoid that.

## Deploy with Docker Compose

Edit the commented values (`ports`, `PATHNAME`, `TOKEN`, `CORS_ORIGIN`) in `compose.yaml`, then run:

```sh
docker compose pull
docker compose up -d
docker compose ps
```

- `./data` next to `compose.yaml` holds the certificate. Docker creates it on first start if it is missing.
- Logging is disabled (`driver: none`), so `docker logs` shows nothing. If the container does not start, comment out the `logging` block, run `docker compose up -d` again and check `docker compose logs`.

The image is built by GitHub Actions (`.github/workflows/docker.yml`) and published to `ghcr.io/lqzhgood/in-lan` for `linux/amd64` and `linux/arm64`. Do not commit a real `TOKEN` to `compose.yaml`, or private keys from `data/`.

## NAS / private-network notes

- Publish the port only on the NAS LAN. Do not configure router port forwarding or expose it through a public reverse proxy.
- If the NAS firewall is enabled, allow the chosen TCP port only from the LAN/VLANs that need to perform the probe.
- Docker port publishing can make a service reachable beyond the host itself; verify the NAS firewall and router rules rather than assuming that “running on a NAS” makes it private.
- The query token is a shared secret. Over plain HTTP it travels unencrypted; use `https://` if traffic crosses a network you do not trust. Query strings can be recorded by clients and intermediaries, so avoid placing the token in public URLs or logs.
- An empty response does not make a listening TCP/HTTP service impossible to discover. It only avoids returning an informative body or disclosing which authorization check failed.

## Container details

- Multi-stage build: the Rust toolchain stays in the builder image, not the runtime image.
- TLS uses rustls with the *ring* crypto backend (TLS 1.2 and 1.3).
- Runs as root so a freshly created `./data` bind mount is writable without a `chown` on the NAS. Files it creates in `./data` are owned by root.
- Listens on `0.0.0.0` inside the container so Docker port publishing can reach it.
- `/data` is the only path that is written to, and only when a self-signed certificate is created.
