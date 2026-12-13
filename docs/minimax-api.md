# MiniMax API and Gateway Media Support (`api.minimax.io`)

This document records the MiniMax contracts used by the gateway. The current
provider documentation was rechecked on 2026-12-13. The gateway exposes image
and video generation through its provider-specific V1 routes; it does not
expose arbitrary MiniMax file-management endpoints.

## Auth

Two namespaces exist on the same host, each with a different auth header:

| Namespace | Auth header |
|---|---|
| `/anthropic/*` | `X-Api-Key: $API_KEY` (the Anthropic SDK style; `Authorization: Bearer` is **rejected** here) |
| `/v1/*` | `Authorization: Bearer $API_KEY` (OpenAI-style) |

The Anthropic-compat surface additionally requires `anthropic-version: 2023-06-01`.

## Chat models available

These chat models are returned by both `/anthropic/v1/models` and `/v1/models`:

- `MiniMax-M3`
- `MiniMax-M2.7` / `MiniMax-M2.7-highspeed`
- `MiniMax-M2.5` / `MiniMax-M2.5-highspeed`
- `MiniMax-M2.1` / `MiniMax-M2.1-highspeed`
- `MiniMax-M2`

The gateway's media catalog also lists supported image and video models. A
model's presence in the model catalog does not mean it supports every media
route; see the per-model `endpoint_support` fields in `GET /v1/models`.

---

## Anthropic-compatible namespace (`/anthropic/v1`)

### `GET /anthropic/v1/models`

```bash
curl -s "https://api.minimax.io/anthropic/v1/models" \
  -H "X-Api-Key: $API_KEY" \
  -H "anthropic-version: 2023-06-01"
```

### `POST /anthropic/v1/messages`

```bash
curl -s "https://api.minimax.io/anthropic/v1/messages" \
  -X POST \
  -H "X-Api-Key: $API_KEY" \
  -H "anthropic-version: 2023-06-01" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "MiniMax-M3",
    "max_tokens": 10,
    "messages": [
      { "role": "user", "content": "hi" }
    ]
  }'
```

### `POST /anthropic/v1/messages/count_tokens`

```bash
curl -s "https://api.minimax.io/anthropic/v1/messages/count_tokens" \
  -X POST \
  -H "X-Api-Key: $API_KEY" \
  -H "anthropic-version: 2023-06-01" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "MiniMax-M3",
    "messages": [
      { "role": "user", "content": "hi" }
    ]
  }'
```

### Anthropic endpoints NOT implemented (404)

- `/anthropic/v1/messages/batches`
- `/anthropic/v1/files`
- `/anthropic/v1/organizations/me`
- `/anthropic/v1/skills`
- `/anthropic/v1/complete`

---

## Native + OpenAI-compat namespace (`/v1`)

### `GET /v1/models`

```bash
curl -s "https://api.minimax.io/v1/models" \
  -H "Authorization: Bearer $API_KEY"
```

### `POST /v1/text/chatcompletion_v2` (native, recommended)

Native MiniMax chat endpoint. Response includes `reasoning_content`,
`audio_content`, and `reasoning_details`.

```bash
curl -s "https://api.minimax.io/v1/text/chatcompletion_v2" \
  -X POST \
  -H "Authorization: Bearer $API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "MiniMax-M3",
    "messages": [
      { "role": "user", "content": "hi" }
    ]
  }'
```

### `POST /v1/text/chatcompletion` (native v1)

```bash
curl -s "https://api.minimax.io/v1/text/chatcompletion" \
  -X POST \
  -H "Authorization: Bearer $API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "MiniMax-M3",
    "messages": [
      { "role": "user", "content": "hi" }
    ]
  }'
```

### `POST /v1/text/completion` (legacy completion)

```bash
curl -s "https://api.minimax.io/v1/text/completion" \
  -X POST \
  -H "Authorization: Bearer $API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "MiniMax-M3",
    "messages": [
      { "role": "user", "content": "hi" }
    ]
  }'
```

### `POST /v1/chat/completions` (OpenAI-compatible)

```bash
curl -s "https://api.minimax.io/v1/chat/completions" \
  -X POST \
  -H "Authorization: Bearer $API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "MiniMax-M3",
    "messages": [
      { "role": "user", "content": "hi" }
    ]
  }'
```

### `POST /v1/embeddings`

Returns a `vectors` field (different shape from OpenAI's `data[]`).

```bash
curl -s "https://api.minimax.io/v1/embeddings" \
  -X POST \
  -H "Authorization: Bearer $API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "embo-01",
    "texts": ["hi"]
  }'
```

### `GET /v1/files/list`

```bash
curl -s "https://api.minimax.io/v1/files/list" \
  -H "Authorization: Bearer $API_KEY"
```

### `POST /v1/files/upload`

Multipart upload. Requires a real file payload.

```bash
curl -s "https://api.minimax.io/v1/files/upload" \
  -X POST \
  -H "Authorization: Bearer $API_KEY" \
  -F "file=@/path/to/file"
```

### `POST /v1/files/delete`

```bash
curl -s "https://api.minimax.io/v1/files/delete" \
  -X POST \
  -H "Authorization: Bearer $API_KEY" \
  -H "Content-Type: application/json" \
  -d '{ "file_id": "<FILE_ID>" }'
```

### `GET /v1/batches`

```bash
curl -s "https://api.minimax.io/v1/batches" \
  -H "Authorization: Bearer $API_KEY"
```

### `POST /v1/batches`

```bash
curl -s "https://api.minimax.io/v1/batches" \
  -X POST \
  -H "Authorization: Bearer $API_KEY" \
  -H "Content-Type: application/json" \
  -d '{}'
```

---

## Image and video generation

The gateway accepts `POST /v1/images/generations`,
`POST /v1/videos/generations`, and `GET /v1/videos/{task_id}`. Requests must
select MiniMax explicitly with the `min:` model prefix. The gateway removes the
prefix before sending the model to the configured MiniMax account.

| Gateway capability | Model IDs accepted by the adapter | MiniMax upstream API |
|---|---|---|
| Image generation | `MiniMax-H3-Image`, `MiniMax-H3-Image-Highspeed` | `POST /v1/images/generations` |
| Legacy image generation | `image-01`, `image-01-live` | `POST /v1/image_generation` |
| H3 video generation and status | `MiniMax-H3`, `MiniMax-H3-Highspeed`, `MiniMax-H3-Lite`, `MiniMax-H3-Max`, `MiniMax-H3-Max-Turbo`, `MiniMax-H3-MG`, `MiniMax-H3-NC` | `POST /v2/video_generation`; poll `GET /v2/query/video_generation/{task_id}` |
| Legacy video generation and status | `MiniMax-Hailuo-2.3`, `MiniMax-Hailuo-2.3-Fast`, `MiniMax-Hailuo-02`, `T2V-01-Director`, `T2V-01`, `I2V-01-Director`, `I2V-01-live`, `I2V-01`, `S2V-01` | `POST /v1/video_generation`; poll `GET /v1/query/video_generation?task_id=...` |

All upstream media calls use `Authorization: Bearer $API_KEY`. The selected
MiniMax account's configured base URL is used. Video task IDs are associated
with the account and API family that created them so status polling returns to
the correct upstream. The gateway maps provider task states to `queued`,
`in_progress`, `completed`, `failed`, or `cancelled`.

For H3 V2 video, a successful task query contains `task.content.url`, which the
gateway returns as `url`. For legacy video, a successful status query contains
`file_id`; the gateway calls `GET /v1/files/retrieve?file_id=...` and returns
`file.download_url` as `url`. MiniMax documents that this download URL is valid
for one hour, so clients should fetch the output promptly.

Current MiniMax references:

- [H3 image generation](https://platform.minimax.io/docs/api-reference/image-generation-h3-generations.md)
- [Legacy text-to-image generation](https://platform.minimax.io/docs/api-reference/image-generation-t2i.md)
- [H3 V2 video task creation](https://platform.minimax.io/docs/api-reference/video-generation-v2-create.md)
- [H3 V2 video task query](https://platform.minimax.io/docs/api-reference/video-generation-v2-query.md)
- [Legacy text-to-video task creation](https://platform.minimax.io/docs/api-reference/video-generation-t2v.md)
- [Legacy video task status](https://platform.minimax.io/docs/api-reference/video-generation-query.md)
- [Video output download URL](https://platform.minimax.io/docs/api-reference/video-generation-download.md)
- [File retrieval](https://platform.minimax.io/docs/api-reference/file-management-retrieve.md)

---

## Other upstream routes not exposed through this gateway

These MiniMax routes do not have a public pass-through route in this gateway:

- Chat: `/v1/text/streamchat`, `/v1/vision`, `/v1/messages`, `/v1/text/anthropic`, `/v1/text/generation`
- Embeddings: `/v1/text/embedding`, `/v1/text/embedding_list`, `/v1/vector/create`
- Files: `/v1/files/list`, `/v1/files/upload`, `/v1/files/delete` (the media adapter calls `/v1/files/retrieve` internally for successful legacy video tasks)
- Audio: `/v1/audio/transcriptions`, `/v1/audio/translations`, `/v1/audio/speech`, `/v1/tts`
- Image: `/v1/image/generation`, `/v1/image/create`, `/v1/image/understand`
- Fine-tuning: `/v1/fine_tuning`, `/v1/fine_tuning/jobs`
- Assistants / threads
- Account: `/v1/user_info`, `/v1/account`, `/v1/api_key`, `/v1/usage`, `/v1/balance`, `/v1/user`
