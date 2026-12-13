# Qwen Images and Video

IO Gateway routes Qwen image and video requests through Qwen Cloud Token Plan or Qwen Model Studio **Compatible** accounts. Keep the existing Token Plan compatible-mode and Anthropic URLs; the adapter derives the Token Plan media origin without changing those chat routes. Model Studio accounts use their workspace origin. Select the model with its `cmp:` prefix. Generic Compatible and Pay-as-you-go accounts cannot use these media routes.

## Supported models

| Gateway model | Gateway route | Qwen request |
| --- | --- | --- |
| `cmp:qwen-image-3.0-pro` | `POST /v1/images/generations` | `POST /api/v1/services/aigc/multimodal-generation/generation` |
| `cmp:wan2.7-image` | `POST /v1/images/generations` | `POST /api/v1/services/aigc/multimodal-generation/generation` |
| `cmp:wan2.7-image-pro` | `POST /v1/images/generations` | `POST /api/v1/services/aigc/multimodal-generation/generation` |
| `cmp:wan3.0-video` | `POST /v1/videos/generations`, then `GET /v1/videos/{task_id}?provider=cmp` | Async video synthesis, then `GET /api/v1/tasks/{task_id}` |

`GET /v1/models` reports image and video support in each Compatible model entry's `endpoint_support`. The flags require an enabled Token Plan or Model Studio account with a valid media origin and that exact model ID. Other Compatible models are rejected before an upstream call.

## Images

Send an OpenAI-shaped image request. The gateway converts the prompt and supported parameters to Qwen's multimodal-generation payload and returns an OpenAI-shaped `data` array.

```sh
curl http://127.0.0.1:8319/v1/images/generations \
  -H "Authorization: Bearer $IO_GATEWAY_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"model":"cmp:qwen-image-3.0-pro","prompt":"A glass greenhouse at dawn","size":"1024x768","n":1,"response_format":"url"}'
```

The gateway accepts `prompt`, `size`, `n`, `seed`, `watermark`, and `response_format` (`url` or `b64_json`). `negative_prompt` and `prompt_extend` are accepted for `qwen-image-3.0-pro`; the Wan 2.7 image models do not support those parameters. `size` accepts `widthxheight` and is translated to Qwen's `width*height` format. The gateway checks each model's documented dimension range before dispatch. Qwen image URLs expire after 24 hours. For `b64_json`, the gateway downloads the returned image without forwarding the account API key, rejects private or loopback destinations, validates DNS results and redirects, and enforces a response size limit.

## Video

Wan 3.0 requests are submitted asynchronously. The response includes a task ID and a `status_url`; poll that URL until the task reaches `completed`, `failed`, or `cancelled`.

```sh
curl http://127.0.0.1:8319/v1/videos/generations \
  -H "Authorization: Bearer $IO_GATEWAY_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"model":"cmp:wan3.0-video","prompt":"A sailboat crosses a quiet lake","size":"1280x720","seconds":"8"}'
```

The gateway sets `X-DashScope-Async: enable`, translates `size` to Wan's `resolution` and `ratio`, and accepts `duration` or OpenAI-style `seconds` from 2 to 30, or `-1` for smart duration. Optional `resolution` (`480P`, `720P`, or `1080P`), `ratio` (`adaptive`, `21:9`, `16:9`, `4:3`, `1:1`, `3:4`, or `9:16`), `prompt_extend`, and `watermark` are passed in the documented Wan parameters. This adapter currently handles text-to-video prompts; it rejects image or other media inputs instead of silently dropping them.

The gateway associates each task with the account that submitted it, so polling uses the same provider origin and credentials. If the task binding is unavailable after a restart, polling tries enabled Wan 3.0 accounts. Provider error details are sanitized. Video status responses expose the normalized state and the completed `video_url` as `url`.

## Official provider references

- [Alibaba Cloud text-to-image guide](https://help.aliyun.com/en/model-studio/text-to-image)
- [Alibaba Cloud Wan text-to-video guide](https://help.aliyun.com/en/model-studio/text-to-video-guide)
- [Alibaba Cloud Wan 3.0 video generation guide](https://help.aliyun.com/en/model-studio/wan3-video-generation-guide)
