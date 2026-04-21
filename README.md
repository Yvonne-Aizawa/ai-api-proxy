# ai-api-proxy

A small Rust reverse proxy that lets OpenClaw (or any OpenAI-compatible client) authenticate with **your own local API key(s)** while the proxy injects a separate upstream `OPENAI_API_KEY`.

## What it does

- Accepts requests on OpenAI-style routes (`/v1`, `/v1/*`).
- Validates the caller's bearer token against `ALLOWED_API_KEYS`.
- Replaces incoming `Authorization` with your configured upstream key.
- Forwards the request to OpenAI (`OPENAI_BASE_URL`, default `https://api.openai.com`).

## Configuration

Set environment variables:

- `OPENAI_API_KEY` (required): real upstream key used by the proxy.
- `ALLOWED_API_KEYS` (required): comma-separated keys accepted from clients (example: `claw-key-1,claw-key-2`).
- `OPENAI_BASE_URL` (optional): upstream base URL, defaults to `https://api.openai.com`.
- `PROXY_HOST` (optional): bind host, defaults to `0.0.0.0`.
- `PROXY_PORT` (optional): bind port, defaults to `8080`.

You can use a `.env` file during development.

## Run

```bash
cargo run
```

## Example client request

```bash
curl http://localhost:8080/v1/models \
  -H "Authorization: Bearer claw-local-key"
```

If `claw-local-key` exists in `ALLOWED_API_KEYS`, the proxy forwards the call with `Authorization: Bearer $OPENAI_API_KEY`.
