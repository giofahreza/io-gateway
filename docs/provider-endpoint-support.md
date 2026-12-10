# Provider Endpoint Support

This reference describes the gateway's current routing and protocol adapters. A path being accepted by the gateway does not mean every provider can handle that protocol: the gateway must also translate the request and, where needed, translate the response back to the client's format.

## Provider selection

Select a provider by prefixing the model ID with its three-letter provider code. The prefix is case-insensitive and is removed before the model ID is sent to the provider adapter.

| Prefix | Provider |
| --- | --- |
| `cod` | Codex |
| `agw` | Antigravity |
| `gem` | Gemini |
| `qwn` | Qwen |
| `dsk` | DeepSeek |
| `grk` | Grok |
| `min` | MiniMax |
| `cop` | Copilot |
| `cld` | Claude |
| `glm` | GLM |
| `cmp` | Compatible API account |
| `ctm` | Custom model alias |

For example, `glm:glm-5.2` selects GLM and sends `glm-5.2` to its adapter. Unprefixed IDs are routed using model-name heuristics; an unrecognized unprefixed ID defaults to Codex. Use an explicit prefix when the provider matters.

## Provider and protocol matrix

“Supported” below describes the gateway adapter. The upstream account must still provide the required model and capabilities.

| Provider | `/v1/responses` | `/v1/chat/completions` | `/claude/v1/messages` | Images and video |
| --- | --- | --- | --- | --- |
| Codex (`cod`) | Supported | Bridged to Responses and back | Legacy request bridge to Responses; response stays Responses-shaped | Raw Codex upstream pass-through; no gateway media adapter |
| Antigravity (`agw`) | Supported | Bridged to Responses and back | Falls back to the Codex bridge; it does not use Antigravity | No provider media adapter |
| Gemini (`gem`) | Supported | Bridged to Responses and back | Falls back to the Codex bridge; it does not use Gemini | No provider media adapter |
| Qwen (`qwn`) | Supported | Bridged to Responses and back | Falls back to the Codex bridge; it does not use Qwen | No provider media adapter |
| DeepSeek (`dsk`) | Supported | Bridged to Responses and back | Falls back to the Codex bridge; it does not use DeepSeek | No provider media adapter |
| Grok (`grk`) | Supported | Bridged to Responses and back | Falls back to the Codex bridge; it does not use Grok | Image and video generation adapters |
| MiniMax (`min`) | Supported | Bridged to Responses and back | Anthropic Messages adapter; returns Anthropic-shaped responses | Image and video generation, plus video status |
| Copilot (`cop`) | Supported | Bridged to Responses and back | Anthropic Messages adapter; returns Anthropic-shaped responses | No provider media adapter |
| Claude (`cld`) | Supported | Bridged to Responses and back | Native Anthropic Messages adapter | No provider media adapter |
| GLM (`glm`) | Supported | Native Chat Completions handler | Anthropic Messages adapter; returns Anthropic-shaped responses | No provider media adapter |
| Compatible (`cmp`) | Supported; native or translated for the configured account | Native or translated for the configured account | Native or translated; returns Anthropic-shaped responses | Rejected by the Compatible adapter |
| Custom (`ctm`) | Supported only on the exact `/responses` path | Bridged to Responses and back | Request is converted to Responses, but the result is not converted back to Anthropic Messages | Rejected; Custom aliases require `/responses` |

### Chat Completions details

Every provider supports `POST /v1/chat/completions`. Responses-backed providers convert the Chat Completions request to Responses, call the provider's Responses adapter, and convert the result back to Chat Completions. GLM and Compatible accounts keep their existing Chat Completions handlers.

The shared bridge supports text, image URL input, tool calls, tool results, and streaming. It does not provide complete parity for every optional Chat Completions field; in particular, sampling settings, token limits, and `response_format` are not currently forwarded through the Responses bridge.

Custom aliases also work on `/v1/chat/completions`: the gateway converts them to Responses before Custom routing, then converts the successful response back to Chat Completions. Custom still requires an exact `responses` internal path, so other routes such as media generation and `/v1/responses/compact` are rejected.

### Anthropic Messages details

Provider-specific Anthropic Messages responses are implemented for Claude, MiniMax, Copilot, GLM, and Compatible accounts. Codex-prefixed and unprefixed models on `/claude/v1/messages` use a bidirectional bridge: Anthropic messages, tools, and tool results are converted to Codex Responses input, and Codex text and completed tool calls are returned as Anthropic JSON or SSE. An incomplete Codex tool call is not finalized for Claude Code to execute.

Custom aliases are also accepted on `/claude/v1/messages` by converting the request to Responses before entering Custom routing. This is only a request conversion: a successful Custom response is not converted back to Anthropic Messages format.

## Other route behavior

- The `/v1` router accepts `POST /v1/responses`, `POST /v1/responses/compact`, and `POST /v1/chat/completions`. It also accepts image/video generation routes and video status reads. Provider adapters determine which of these paths they can actually serve.
- `/v1/responses/compact` has dedicated compact handling for Antigravity; Codex forwards it to its Responses upstream. Custom aliases reject it because their path must be exactly `responses`. Other provider adapters do not have a dedicated compact handler.
- `GET` and `DELETE /v1/responses/{id}` are routed to Codex, regardless of which provider handled the original create request.
- Only Grok and MiniMax have explicit image/video generation adapters. `GET /v1/videos/{id}` is routed to MiniMax for status checks. Codex media routes are passed through to its upstream, so support depends on that upstream.
- `GET /v1/models` and model detail reads use the unified model catalog. The Claude surface exposes model listing at `/claude/models` and `/claude/v1/models`.
- The Codex surface exposes `GET /codex/models`, `POST /codex/responses`, and `POST /codex/responses/compact`.
- `/claude/responses` has a narrower provider-specific route than `/v1/responses`: it directly dispatches Custom, MiniMax, Copilot, GLM, Compatible, and Claude. Other targets fall back to Codex. The Claude surface's Messages route is `/claude/v1/messages`.

## Interpreting the Custom model error

The error `custom models currently support /responses requests` is generated by the gateway's Custom alias handler when a `ctm:` request reaches it on a path other than exactly `responses`. Chat Completions requests are now converted to that internal path before alias dispatch. The error can still occur on other routes, such as media generation or `/v1/responses/compact`.

## Source map

- [Versioned route acceptance](../src/source/v1/route.rs) and [provider selection and request routing](../src/source/v1/provider.rs), [V1 dispatch](../src/source/v1/mod.rs)
- [Claude-compatible route selection](../src/source/claude/route.rs) and [provider dispatch and legacy request conversion](../src/source/claude/mod.rs)
- [Chat Completions bridge](../src/source/v1/chat_bridge.rs), [provider dispatch and response conversion](../src/main.rs)
- [Compatible API protocol selection](../src/target/compatible/api.rs)
