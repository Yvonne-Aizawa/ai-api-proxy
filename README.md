# ai-api-proxy

A small Rust reverse proxy that lets clients authenticate with **your own local API key(s)** while the proxy injects provider-specific upstream credentials.

## What it does

- Supports multiple upstream providers:
  - OpenAI via `/v1` and `/v1/*`.
  - Home Assistant via `/proxy/homeassistant` and `/proxy/homeassistant/*`.
  - CalDAV via `/proxy/caldav` and `/proxy/caldav/*`.
- Validates the caller's bearer token against `ALLOWED_API_KEYS`.
- Replaces incoming `Authorization` with provider-specific upstream auth.
- Includes a dedicated request-rewriter hook for Home Assistant service calls.

## Configuration

Set environment variables:

- `OPENAI_API_KEY` (required): real upstream key used for OpenAI.
- `ALLOWED_API_KEYS` (required): comma-separated keys accepted from clients (example: `claw-key-1,claw-key-2`).
- `OPENAI_BASE_URL` (optional): upstream base URL, defaults to `https://api.openai.com`.
- `HOMEASSISTANT_BASE_URL` (optional): enables Home Assistant proxying when set.
- `HOMEASSISTANT_API_KEY` (required if Home Assistant enabled): Home Assistant bearer token.
- `CALDAV_BASE_URL` (optional): enables CalDAV proxying when set.
- `CALDAV_USERNAME` and `CALDAV_PASSWORD` (required if CalDAV enabled): CalDAV basic auth credentials.
- `PROXY_HOST` (optional): bind host, defaults to `0.0.0.0`.
- `PROXY_PORT` (optional): bind port, defaults to `8080`.

You can use a `.env` file during development.

## Run

```bash
cargo run
```

## Example client requests

```bash
curl http://localhost:8080/v1/models \
  -H "Authorization: Bearer claw-local-key"
```

```bash
curl http://localhost:8080/proxy/homeassistant/services/light/turn_on \
  -H "Authorization: Bearer claw-local-key" \
  -H "Content-Type: application/json" \
  -d '{"entity_id":"light.kitchen"}'
```

If `claw-local-key` exists in `ALLOWED_API_KEYS`, the proxy forwards the call using provider-specific upstream credentials.
