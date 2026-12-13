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
| Codex (`cod`) | Supported | Bridged to Responses and back | Bidirectional Anthropic Messages bridge to Codex Responses; Claude IDs require an explicit compatible model-name override | Rejected before upstream dispatch; no gateway media adapter |
| Antigravity (`agw`) | Supported | Bridged to Responses and back | Rejected as unsupported on the Claude Messages endpoint | No provider media adapter |
| Gemini (`gem`) | Supported | Bridged to Responses and back | Rejected as unsupported on the Claude Messages endpoint | No provider media adapter |
| Qwen (`qwn`) | Supported | Bridged to Responses and back | Rejected as unsupported on the Claude Messages endpoint | No provider media adapter |
| DeepSeek (`dsk`) | Supported | Bridged to Responses and back | Rejected as unsupported on the Claude Messages endpoint | No provider media adapter |
| Grok (`grk`) | Supported | Bridged to Responses and back | Rejected as unsupported on the Claude Messages endpoint | Image and video generation adapters |
| MiniMax (`min`) | Supported | Bridged to Responses and back | Anthropic Messages adapter; returns Anthropic-shaped responses | Image and video generation, plus video status |
| Copilot (`cop`) | Supported | Bridged to Responses and back | Anthropic Messages adapter; returns Anthropic-shaped responses | No provider media adapter |
| Claude (`cld`) | Supported | Bridged to Responses and back | Native Anthropic Messages adapter | No provider media adapter |
| GLM (`glm`) | Supported | Native Chat Completions handler | Anthropic Messages adapter; returns Anthropic-shaped responses | No provider media adapter |
| Compatible (`cmp`) | Supported for generic Compatible services; Qwen Model Studio accounts do not use Responses | Supported for generic Compatible services; Qwen Model Studio accounts do not use Chat Completions | Supported for generic Compatible services; Qwen Model Studio accounts do not use Messages | Generic Compatible and Qwen Pay-as-you-go accounts are rejected by media adapters; Qwen Token Plan and Model Studio support only the exact audio, image, and video model families below |
| Custom (`ctm`) | Supported only on the exact `/responses` path | Bridged to Responses and back | Rejected; custom aliases can target providers whose Responses output is not translated back to Anthropic Messages | Rejected; Custom aliases require `/responses` |

### Chat Completions details

Every provider supports `POST /v1/chat/completions`. Responses-backed providers convert the Chat Completions request to Responses, call the provider's Responses adapter, and convert the result back to Chat Completions. GLM and Compatible accounts keep their existing Chat Completions handlers.

The shared bridge supports text, image URL input, tool calls, tool results, and streaming. It does not provide complete parity for every optional Chat Completions field; in particular, sampling settings, token limits, and `response_format` are not currently forwarded through the Responses bridge.

Streaming is incremental only where the selected adapter consumes and forwards upstream events. Antigravity, Gemini, Qwen, and DeepSeek currently buffer the full upstream response before rendering a downstream SSE response.

Custom aliases also work on `/v1/chat/completions`: the gateway converts them to Responses before Custom routing, then converts the successful response back to Chat Completions. Custom still requires an exact `responses` internal path, so other routes such as media generation and `/v1/responses/compact` are rejected.

### Anthropic Messages details

Provider-specific Anthropic Messages responses are implemented for Claude, MiniMax, Copilot, GLM, and Compatible accounts. Copilot converts Messages requests to its Responses or Chat Completions protocol and converts the result back to Anthropic JSON or synthetic SSE after the upstream response completes. GLM uses its native Anthropic path for subscription accounts and translates through Chat Completions for API-key accounts. Compatible accounts use their configured native or translated protocol. Codex-prefixed and unprefixed models on `/claude/v1/messages` use a bidirectional bridge: Anthropic messages, tools, and tool results are converted to Codex Responses input, and Codex text and completed tool calls are returned as Anthropic JSON or SSE. The bridge omits Anthropic `max_tokens` because the Codex upstream rejects the corresponding Responses field `max_output_tokens`. An incomplete Codex tool call is not finalized for Claude Code to execute. A Claude model name explicitly routed to Codex must first be mapped to a Codex-compatible model through the `apis.claude` model-name override; the gateway does not guess a mapping.

Custom aliases are rejected on `/claude/v1/messages`. A custom alias can target providers whose Responses output is not translated back to Anthropic Messages, so the endpoint returns a source-protocol 400 before dispatch. Antigravity, Gemini, Qwen, DeepSeek, and Grok prefixes are also rejected; they are never stripped and sent to Codex.

## Other route behavior

- Bare OpenAI paths such as `POST /responses`, `POST /chat/completions`, and `GET /models` remain backward-compatible aliases for their `/v1/*` routes. They use the same provider dispatch, response/error behavior, and `apis.v1` model-name override scope. Bare compact, media, model-detail, video-status, and response-ID paths follow the same V1 route rules as their prefixed forms.
- The `/v1` router accepts `POST /v1/responses`, `POST /v1/responses/compact`, and `POST /v1/chat/completions`. It also accepts image/video generation routes and video status reads. Provider adapters determine which of these paths they can actually serve.
- The `/v1` router also accepts `POST /v1/audio/transcriptions`, `POST /v1/audio/speech`, and `GET /v1/realtime` for WebSocket upgrades. These routes require explicit `cmp:` routing to a Qwen Token Plan or Model Studio Compatible account and an exact model match: `qwen-audio-3.0-asr-flash`, `qwen-audio-3.0-tts-plus`, or `qwen-audio-3.0-realtime-plus`, respectively. Generic Compatible services, Qwen Pay-as-you-go, Qwen OAuth (`qwn:`), and unrelated model families are rejected before upstream dispatch.
- The Qwen media adapter maps ASR to `/api/v1/services/aigc/multimodal-generation/generation`, TTS to `/api/v1/services/audio/tts/SpeechSynthesizer`, and realtime to WebSocket `/api-ws/v1/realtime`. Token Plan uses its official root-level media host while keeping its chat URLs; Model Studio uses the configured workspace. See [Qwen Audio](qwen-model-studio-audio.md) for request/response conversion, account setup, managed-key accounting, and provider references.
- `POST /v1/images/generations`, `POST /v1/videos/generations`, and `GET /v1/videos/{task_id}?provider=cmp` also route to Qwen Token Plan or Model Studio for the exact models `qwen-image-3.0-pro`, `wan2.7-image`, `wan2.7-image-pro`, and `wan3.0-video`. Image requests are converted to the Qwen multimodal generation schema; video requests are submitted asynchronously and polled through `/api/v1/tasks/{task_id}` using the account that created the task. See [Qwen Images and Video](qwen-model-studio-media.md).
- Compatible model entries include an `endpoint_support` object for audio, realtime, image, and video capabilities. Each flag is computed from an enabled Qwen Token Plan or Model Studio account with a valid media origin and an exact model family. A model's presence in `/v1/models` alone does not grant an endpoint.
- `/v1/responses/compact` has dedicated compact handling for Antigravity; Codex forwards it to its Responses upstream. Custom aliases reject it because their path must be exactly `responses`. Other provider targets receive a source-protocol 400 because they do not have a compact adapter. `/codex/responses/compact` applies the same target restriction.
- `GET` and `DELETE /v1/responses/{id}` return 501 because the gateway and its adapters do not store completed responses for later retrieval or deletion.
- Grok, MiniMax, Qwen Token Plan, and Qwen Model Studio have gateway image/video generation adapters. Grok image generation is restricted to `grok-imagine-image-2.0`; Grok video generation is restricted to `grok-imagine-video-1.5` and `grok-imagine-video-1.5-lite`. MiniMax model support is listed per model in its provider catalog, including H3 image models, H3 V2 video variants, and retained legacy models. Qwen supports the exact image and video models listed above. Other provider targets, including Codex and custom aliases, receive a source-protocol 400 before upstream dispatch; the gateway does not raw-forward media requests. `GET /v1/videos/{task_id}` polls MiniMax by default; Grok and Qwen task URLs include `?provider=grk` and `?provider=cmp`, and the gateway also honors live task bindings. This matches xAI's [video API reference](https://docs.grok.com/developers/rest-api-reference/inference/videos), which documents `POST /v1/videos/generations` and `GET /v1/videos/{request_id}`, and [video generation guide](https://docs.grok.com/developers/model-capabilities/video/generation). MiniMax's provider-specific endpoints are described in the [MiniMax API guide](minimax-api.md).
- OpenAI's Videos API is not implemented at `POST /v1/videos` or `GET /v1/videos/{id}/content`: OpenAI's [official deprecations page](https://developers.openai.com/api/docs/deprecations#past-deprecations) lists a September 24, 2026 shutdown and no one-to-one replacement. The gateway's `/v1/videos/generations` and `/v1/videos/{task_id}` paths are separate provider-specific adapters; they do not imply support for the retired OpenAI Videos API.
- `GET /v1/models` and model detail reads use the unified model catalog. The Claude surface exposes model listing at `/claude/models` and `/claude/v1/models`.
- The Codex surface exposes `GET` or `HEAD /codex/models`, `POST /codex/responses`, and `POST /codex/responses/compact`. `HEAD` returns the catalog status and headers without the JSON body.
- `/claude/responses` uses the same provider-prefix validation and provider adapters as `/v1/responses`. The Claude surface's Messages route is `/claude/v1/messages`.
- `/claude/responses` speaks the OpenAI Responses protocol, so gateway-generated errors use the OpenAI error envelope. Model-name override lookup still uses the `apis.claude` scope for this path.

## Interpreting the Custom model error

The error `custom models currently support /responses requests` is generated by the gateway's Custom alias handler when a `ctm:` request reaches it on a path other than exactly `responses`. Chat Completions requests are now converted to that internal path before alias dispatch. The error can still occur on other routes, such as media generation or `/v1/responses/compact`.

## Source map

- [Versioned route acceptance](../src/source/v1/route.rs) and [provider selection and request routing](../src/source/v1/provider.rs), [V1 dispatch](../src/source/v1/mod.rs)
- [Claude-compatible route selection](../src/source/claude/route.rs) and [provider dispatch and legacy request conversion](../src/source/claude/mod.rs)
- [Chat Completions bridge](../src/source/v1/chat_bridge.rs), [provider dispatch and response conversion](../src/main.rs)
- [Compatible API protocol selection](../src/target/compatible/api.rs)
