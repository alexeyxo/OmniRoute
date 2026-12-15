# Connect Codex CLI to OmniRoute

Connect a provider in the dashboard, select an available model and create a client API key. Set `OMNIROUTE_API_KEY` on the machine running Codex. Back up `~/.codex/config.toml` and update the following fields while preserving your other settings.

```toml
model_provider = "omniroute"
model = "provider/model"

[model_providers.omniroute]
name = "OmniRoute"
base_url = "http://127.0.0.1:20128/v1"
env_key = "OMNIROUTE_API_KEY"
wire_api = "responses"
```

Replace `provider/model` with an ID from your model list. The loopback URL works for a local installation or an SSH tunnel. For remote HTTPS access, use `https://router.example.org/v1` with your domain. From the client machine, verify that `GET /v1/models` succeeds with the header `Authorization: Bearer <key>`.
