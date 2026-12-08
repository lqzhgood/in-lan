# in-lan

A tiny HTTP reachability probe intended for deployment on a private LAN. Every authorized HTTP request, regardless of method or URL path (unless restricted), receives `200 OK` with the body `ok`.

Unauthorized requests receive an empty `404 Not Found` response. The service does not return an error message or a server banner, and it intentionally does not log request URLs (which could contain the query token).

## Configuration

| Environment variable | Default | Description |
| --- | --- | --- |
| `PORT` | `8080` | HTTP listen port inside the container |
| `PATHNAME` | empty | Optional exact URL path restriction, for example `/health` |
| `TOKEN` | empty | Optional token required in the `token` query parameter |

- Empty `PATHNAME`: any request path is accepted.
- Non-empty `PATHNAME`: the request path must match exactly.
- Empty `TOKEN`: authentication is disabled.
- Non-empty `TOKEN`: exactly one `token` query parameter must match.
- If either configured check fails, the response is an empty `404`.
- The token comparison uses a constant-time byte comparison.

## Run locally

Install Rust, then:

```sh
cargo test
cargo run
```

Try it:

```sh
curl -i http://127.0.0.1:8080/anything
```

## Build and run with Docker

Build the image:

```sh
docker build -t in-lan:local .
```

Run with defaults:

```sh
docker run -d --name in-lan --restart unless-stopped -p 8080:8080 in-lan:local
```

Run with a path and token:

```sh
docker run -d --name in-lan --restart unless-stopped \
  -p 8080:8080 \
  -e PATHNAME=/health \
  -e TOKEN='replace-with-a-long-random-value' \
  in-lan:local
```

Verify:

```sh
curl -i 'http://127.0.0.1:8080/health?token=replace-with-a-long-random-value'
curl -i 'http://127.0.0.1:8080/health?token=wrong'
```

## Deploy with Docker Compose

Edit the comments-annotated values (`ports`, `PATHNAME`, `TOKEN`) in `compose.yaml`, then run:

```sh
docker compose pull
docker compose up -d
docker compose logs
```

The image is built by GitHub Actions (`.github/workflows/docker.yml`) and published to `ghcr.io/lqzhgood/in-lan` for `linux/amd64` and `linux/arm64`. Do not commit a real `TOKEN` to `compose.yaml`.

## NAS / private-network notes

- Publish the port only on the NAS LAN. Do not configure router port forwarding or expose it through a public reverse proxy.
- If the NAS firewall is enabled, allow the chosen TCP port only from the LAN/VLANs that need to perform the probe.
- Docker port publishing can make a service reachable beyond the host itself; verify the NAS firewall and router rules rather than assuming that “running on a NAS” makes it private.
- The query token is a shared secret, not encryption. Use it only over a trusted private network, or put the service behind HTTPS if traffic crosses an untrusted network. Query strings can be recorded by clients and intermediaries, so avoid placing the token in public URLs or logs.
- An empty response does not make a listening TCP/HTTP service impossible to discover. It only avoids returning an informative body or disclosing which authorization check failed.

## Container details

- Multi-stage build: the Rust toolchain stays in the builder image, not the runtime image.
- Runs as an unprivileged user (UID/GID 10001).
- Listens on `0.0.0.0` inside the container so Docker port publishing can reach it.
- No persistent volume is required.
