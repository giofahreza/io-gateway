# IO Gateway Docs

The [website](https://gateway.giofahreza.com) and [documentation site](https://gateway.giofahreza.com/docs/) are the main entry points for complete user guides. The root README stays a quick overview; this directory holds additional repository references.

## Guides

- [Terminal UI: previews, installation, and animated themes](https://gateway.giofahreza.com/docs/terminal-ui/) - install `iogw` with or without optional Café, Office, and Station packs; connect to a remote gateway and learn the shared controls.
- [Operator Guide](operator-guide.md) - setup, configuration, provider login, routing, API surface, deployment, testing, and troubleshooting.
- [Codex reset-credit automation](codex-reset-credit-automation.md) - safely preserve and redeem expiring Codex rate-limit reset credits through managed local Codex App Server profiles with required ChatGPT-email bindings.
- [Account credits and limit resets](account-credits-and-resets.md) - Codex and Claude credit balances, reset controls and opt-in Claude scheduling in the web UI, TUI, and io-workbench, plus recovery behavior.

Runtime docs are also exposed by the app:

- Swagger UI: `/docs/`
- OpenAPI JSON: `/api-docs/openapi.json`

- [Compatible APIs](compatible-apis.md) — add and manage OpenAI-compatible and Anthropic-compatible services, plus Qwen Model Studio media accounts.
- [Qwen Model Studio Audio](qwen-model-studio-audio.md) — configure a workspace and use Qwen ASR, TTS, and realtime routes through `cmp:`.
- [Qwen Model Studio Images and Video](qwen-model-studio-media.md) — use Qwen Image 3.0 Pro, Wan 2.7 Image, and Wan 3.0 Video through `cmp:`.
- [Provider endpoint support](provider-endpoint-support.md) — see which gateway adapters support Responses, Chat Completions, Anthropic Messages, audio, image, and video routes.
