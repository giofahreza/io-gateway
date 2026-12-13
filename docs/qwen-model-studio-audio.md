# Qwen Audio

IO Gateway supports Qwen ASR, TTS, and realtime through explicitly configured **Compatible** accounts for Qwen Cloud Token Plan and Qwen Model Studio. This is separate from Qwen OAuth (`qwn:`) and Pay-as-you-go accounts. Clients keep the `cmp:` prefix; the audio adapter removes it only when building the provider request.

If you already use Qwen Cloud Token Plan, keep its existing compatible-mode and Anthropic URLs. The media adapter derives `https://token-plan.maas.qwencloudapi.com` from the saved compatible-mode URL and calls Qwen's root-level media API. It does not change either chat URL. Model Studio accounts continue to use their workspace origin.

## Configure an account

For a Token Plan account, choose **Add account → Compatible API → Qwen Cloud Token Plan** and keep the standard URLs shown by the editor. Add the audio model IDs to the account if they are not already listed.

For Model Studio, choose **Add account → Compatible API → Qwen Model Studio**. Enter a name, the workspace origin, the Model Studio API key, and the upstream model IDs. The workspace origin must include the workspace ID and region in its host, for example:

```text
https://<workspace-id>.cn-beijing.maas.aliyuncs.com
```

Do not append `/v1` or an API path. The adapter adds the Model Studio service path. This account type uses one workspace URL and does not use the OpenAI/Anthropic format selector. Enter model IDs without `cmp:`:

```text
qwen-audio-3.0-asr-flash
qwen-audio-3.0-tts-plus
qwen-audio-3.0-realtime-plus
```

Model Studio model discovery is not offered in this editor; enter the IDs manually. The API key is stored with the account and is never returned in account details.

In the TUI, choose **13 / Qwen Model Studio** when adding an account, or select **4 / Qwen Model Studio** in the Compatible account editor. Enter the same workspace origin and upstream model IDs. The account can also be created or edited through the Compatible account management API.

## Supported models and routes

| Gateway model | Route | Upstream request |
| --- | --- | --- |
| `cmp:qwen-audio-3.0-asr-flash` | `POST /v1/audio/transcriptions` | `POST /api/v1/services/aigc/multimodal-generation/generation` |
| `cmp:qwen-audio-3.0-tts-plus` | `POST /v1/audio/speech` | `POST /api/v1/services/audio/tts/SpeechSynthesizer` |
| `cmp:qwen-audio-3.0-realtime-plus` | `GET /v1/realtime?model=cmp%3Aqwen-audio-3.0-realtime-plus` | WebSocket `/api-ws/v1/realtime?model=qwen-audio-3.0-realtime-plus` |

The gateway API key authenticates the client request. The selected Compatible account supplies the upstream credential and origin. Token Plan media requests use the official Token Plan host; Model Studio requests use a validated workspace origin of the form `https://{workspaceId}.{region}.maas.aliyuncs.com`. Generic Compatible accounts, Pay-as-you-go accounts, and Qwen OAuth accounts cannot use these Qwen-only audio routes. A model appearing in `/v1/models` does not mean it supports every route: model entries include `endpoint_support` metadata for transcription, speech, realtime, image generation, and video generation.

### Transcription (ASR)

Upload multipart form data with a `model` and `file`. Optional fields include `language`, `prompt`, `response_format`, and `stream`.

```sh
curl http://127.0.0.1:8319/v1/audio/transcriptions \
  -H "Authorization: Bearer $IO_GATEWAY_KEY" \
  -F 'model=cmp:qwen-audio-3.0-asr-flash' \
  -F 'file=@speech.wav' \
  -F 'language=en' \
  -F 'response_format=verbose_json' \
  -F 'timestamp_granularities[]=segment' \
  -F 'timestamp_granularities[]=word'
```

The adapter accepts AAC, AMR, AVI, FLAC, FLV, M4A, MKV, MOV, MP3, MP4, MPEG, OGG, OPUS, WAV, WEBM, WMA, and WMV files. It sends the file as a base64 data URI, maps `language` to the provider's `language_hints`, and maps `prompt` to text context. Supported response formats are `json`, `text`, `verbose_json`, `srt`, and `vtt`. Subtitle output is built from returned sentence timestamps. `verbose_json` includes `language`, using `unknown` when neither the provider nor the request gives a language. It accepts repeated `timestamp_granularities[]` fields with `segment` and/or `word`; when omitted, it returns segment timestamps by default. The response includes only the selected `segments` and `words` arrays, maps Qwen millisecond word times to seconds, preserves word punctuation, and maps reported input duration to OpenAI's `usage` shape. Diarized output is not implemented.

The gateway applies its configured request-body limit to the complete multipart request, including framing overhead. The default maximum is 16 MiB. Configure `request_body_limit_enabled` and `max_request_body_bytes` to change this limit; see the [operator guide](operator-guide.md).

The adapter sets `X-DashScope-SSE: enable` when the client sends `stream=true`, and `disable` otherwise. Qwen Audio 3.0 ASR Flash can return provider SSE for audio that is at least one minute long. The gateway converts those provider events into transcription SSE while streaming. If the provider returns one JSON result instead, the gateway converts that result to transcription SSE after completion. For non-streaming client requests, an SSE provider response is collected and converted to the requested response format.

### Speech (TTS)

Send an OpenAI-compatible JSON request. `response_format` supports `mp3` (default), `opus`, `wav`, and `pcm`; `speed` must be between `0.5` and `2.0`. Optional `language` and `instructions` are mapped to provider hints. Use a documented voice for the selected Qwen TTS model, such as `longanlingxin` for `qwen-audio-3.0-tts-plus`.

```sh
curl http://127.0.0.1:8319/v1/audio/speech \
  -H "Authorization: Bearer $IO_GATEWAY_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"model":"cmp:qwen-audio-3.0-tts-plus","input":"Hello there.","voice":"longanlingxin","response_format":"mp3"}' \
  --output speech.mp3
```

By default the gateway returns audio bytes. Set `stream=true` for incremental audio bytes or `stream_format="sse"` for `audio.speech.started`, `audio.speech.delta`, and `audio.speech.done` events. The gateway sets `X-DashScope-SSE: enable` only for streaming requests; it omits that header for completed JSON responses, as required by the provider contract.

Qwen can return audio bytes, SSE audio chunks, base64 audio in JSON, or a temporary audio URL. Its documented URL is valid for 24 hours and the hostname is not fixed. When fetching URL output, the gateway requires HTTPS, rejects credentials and private or loopback destinations, validates every redirect and resolved address, and does not send the account API key to the download host.

### Realtime

Open a WebSocket connection to `/v1/realtime` with the explicit `model` query and a gateway bearer key. The gateway authenticates the upstream handshake using the selected account's key, removes the `cmp:` prefix, and forwards text, binary, ping/pong, and close frames in both directions. Provider close codes are retained while provider-supplied close reasons are replaced with a fixed message. Only the `model` query is sent upstream; other client query parameters are discarded.

## API-key accounting and errors

Every dispatch passes through managed API-key authorization, account scope, request limits, renewable quotas, and budget reservation. Request-count quotas apply to ASR, TTS, and realtime. Audio input cannot be measured reliably for strict input-token policies, so ASR and realtime requests with such a policy fail before provider dispatch. Realtime sessions without reportable final usage settle conservatively as unknown. When Qwen reports ASR duration or TTS character usage without token counts, usage history retains that provider-reported value without treating it as tokens; token-based budgets remain conservatively settled as unknown.

Provider error bodies and WebSocket close reasons are not returned to clients. The gateway returns bounded, sanitized errors and does not log the provider key or audio data. Cancellation stops the streamed upstream response and settles managed-key accounting once without marking the provider account unhealthy.

## Official provider references

- [OpenAI audio transcription API reference](https://developers.openai.com/api/reference/resources/audio/subresources/transcriptions/methods/create)
- [Alibaba Cloud Qwen Audio ASR HTTP API](https://help.aliyun.com/en/model-studio/qwen-audio-asr-http-api)
- [Alibaba Cloud Qwen Audio TTS HTTP API](https://help.aliyun.com/en/model-studio/qwen-audio-tts-http-api)
- [Alibaba Cloud Qwen Audio realtime WebSocket access](https://help.aliyun.com/en/model-studio/audio-realtime-websocket-access)

## Video API routes

The OpenAI Videos API is not exposed as `POST /v1/videos` or `GET /v1/videos/{id}/content`. OpenAI's [official deprecations page](https://developers.openai.com/api/docs/deprecations#past-deprecations) lists September 24, 2026 as the shutdown date and says there is no one-to-one replacement. The gateway's separate provider-specific `/v1/videos/generations` and `/v1/videos/{task_id}` routes remain available only through their implemented media adapters.
