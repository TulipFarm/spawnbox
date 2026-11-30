# Example Templates

Ready-to-customize Spawnbox `TemplateSpec` files for common sandbox workloads.
Unlike the coding agent templates directly in `templates/`, these examples are
not auto-built by `deploy/install.sh`; build only the ones you need.

| File | Template name | Base image | Resources | Purpose |
| --- | --- | --- | --- | --- |
| `browser-playwright.json` | `browser-playwright` | `node:26-bookworm-slim` | 2 vCPU, 2048 MiB, 20 GiB | Headless Chromium + Playwright on Node.js 26 (non-root safe) |
| `web-app.json` | `web-app` | `node:26-bookworm-slim` | 2 vCPU, 2048 MiB, 20 GiB | Node.js 26 + pnpm runtime for Next.js, Vite, or Express services |
| `mcp-server.json` | `mcp-server` | `node:26-bookworm-slim` | 2 vCPU, 1024 MiB, 10 GiB | Node.js 26 (`tsx`) + Python 3 (`mcp`, `uvicorn`) for Streamable HTTP MCP servers |
| `python-data.json` | `python-data` | `python:3.12-slim-bookworm` | 2 vCPU, 2048 MiB, 10 GiB | Python 3.12 virtualenv with `numpy`, `pandas`, and headless `matplotlib` |

## Usage

Build a template with the Spawnbox CLI:

```sh
spawnbox templates build templates/examples/browser-playwright.json
```

Check build status, then create a sandbox from the template:

```sh
spawnbox templates ls
spawnbox create --template browser-playwright
```

To customize a template (for example, adding your own packages, pinning a
container image digest, or tuning `resources`), copy the file, edit `name` and
`setup`, and pass it to `spawnbox templates build`.
