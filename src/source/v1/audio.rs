use axum::http::{HeaderMap, StatusCode};
use bytes::{Bytes, BytesMut};
use std::{collections::HashMap, ops::Range};

#[derive(Clone, Debug)]
pub struct MultipartPart {
    pub name: String,
    pub filename: Option<String>,
    pub content_type: Option<String>,
    pub data: Bytes,
    data_range: Range<usize>,
}

#[derive(Clone, Debug)]
pub struct MultipartForm {
    pub parts: Vec<MultipartPart>,
}

impl MultipartForm {
    pub fn first(&self, name: &str) -> Option<&MultipartPart> {
        self.parts.iter().find(|part| part.name == name)
    }

    pub fn text(&self, name: &str) -> Option<&str> {
        let part = self.first(name)?;
        if part.filename.is_some() {
            return None;
        }
        std::str::from_utf8(&part.data).ok()
    }
}

pub fn is_multipart_content_type(headers: &HeaderMap) -> bool {
    headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|media_type| {
            media_type
                .trim()
                .eq_ignore_ascii_case("multipart/form-data")
        })
}

/// Rewrites one text field without re-encoding any multipart framing or data.
/// The callback receives the original field value and can decline a rewrite.
pub fn rewrite_text_field(
    headers: &HeaderMap,
    body: &Bytes,
    field_name: &str,
    replacement: impl FnOnce(&str) -> Option<String>,
) -> Result<Option<Bytes>, &'static str> {
    let form = parse_multipart(headers, body)?;
    let Some(part) = form.first(field_name) else {
        return Ok(None);
    };
    if part.filename.is_some() {
        return Ok(None);
    }
    let Ok(value) = std::str::from_utf8(&part.data) else {
        return Ok(None);
    };
    let Some(replacement) = replacement(value) else {
        return Ok(None);
    };
    if replacement.chars().any(char::is_control) {
        return Ok(None);
    }

    let range = part.data_range.clone();
    let mut rewritten = BytesMut::with_capacity(body.len() - range.len() + replacement.len());
    rewritten.extend_from_slice(&body[..range.start]);
    rewritten.extend_from_slice(replacement.as_bytes());
    rewritten.extend_from_slice(&body[range.end..]);
    Ok(Some(rewritten.freeze()))
}

pub fn parse_multipart(headers: &HeaderMap, body: &Bytes) -> Result<MultipartForm, &'static str> {
    let content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .ok_or("Content-Type must be multipart/form-data")?;
    let mut segments = content_type.split(';');
    if !segments.next().is_some_and(|media_type| {
        media_type
            .trim()
            .eq_ignore_ascii_case("multipart/form-data")
    }) {
        return Err("Content-Type must be multipart/form-data");
    }
    let boundary = segments
        .filter_map(|segment| segment.trim().split_once('='))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("boundary"))
        .map(|(_, value)| value.trim().trim_matches('"'))
        .filter(|value| {
            !value.is_empty()
                && value.len() <= 70
                && value.is_ascii()
                && !value.bytes().any(|byte| byte.is_ascii_control())
        })
        .ok_or("multipart/form-data boundary is missing or invalid")?;

    let marker = format!("--{boundary}").into_bytes();
    let mut position = 0;
    let mut parts = Vec::new();
    if !body.starts_with(&marker) {
        return Err("multipart/form-data body does not start with its boundary");
    }

    loop {
        if body.get(position..position + marker.len()) != Some(marker.as_slice()) {
            return Err("malformed multipart/form-data boundary");
        }
        position += marker.len();
        if body.get(position..position + 2) == Some(b"--") {
            break;
        }
        if body.get(position..position + 2) != Some(b"\r\n") {
            return Err("malformed multipart/form-data boundary");
        }
        position += 2;

        let headers_end = find_bytes(&body[position..], b"\r\n\r\n")
            .map(|index| position + index)
            .ok_or("multipart/form-data part headers are incomplete")?;
        let raw_headers = std::str::from_utf8(&body[position..headers_end])
            .map_err(|_| "multipart/form-data part headers are invalid")?;
        let (name, filename, part_content_type) = parse_part_headers(raw_headers)?;
        let data_start = headers_end + 4;
        let next_boundary = [b"\r\n".as_slice(), marker.as_slice()].concat();
        let boundary_start = find_bytes(&body[data_start..], &next_boundary)
            .map(|index| data_start + index)
            .ok_or("multipart/form-data part is missing its closing boundary")?;
        let data_range = data_start..boundary_start;
        parts.push(MultipartPart {
            name,
            filename,
            content_type: part_content_type,
            data: body.slice(data_range.clone()),
            data_range,
        });
        position = boundary_start + 2;
    }

    if parts.is_empty() {
        return Err("multipart/form-data body contains no fields");
    }
    Ok(MultipartForm { parts })
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn parse_part_headers(
    headers: &str,
) -> Result<(String, Option<String>, Option<String>), &'static str> {
    let mut name = None;
    let mut filename = None;
    let mut content_type = None;
    for line in headers.split("\r\n") {
        let (key, value) = line
            .split_once(':')
            .ok_or("multipart/form-data part header is invalid")?;
        if key.trim().eq_ignore_ascii_case("content-disposition") {
            let mut pieces = value.trim().split(';');
            if !pieces
                .next()
                .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("form-data"))
            {
                return Err("multipart/form-data Content-Disposition is invalid");
            }
            for parameter in pieces {
                let Some((parameter_name, parameter_value)) = parameter.trim().split_once('=')
                else {
                    continue;
                };
                let parameter_value = parameter_value.trim().trim_matches('"');
                if parameter_name.trim().eq_ignore_ascii_case("name") {
                    name = Some(parameter_value.to_string());
                } else if parameter_name.trim().eq_ignore_ascii_case("filename") {
                    filename = Some(parameter_value.to_string());
                }
            }
        } else if key.trim().eq_ignore_ascii_case("content-type") {
            content_type = Some(value.trim().to_string());
        }
    }
    let name = name
        .filter(|name| !name.is_empty() && !name.chars().any(char::is_control))
        .ok_or("multipart/form-data part is missing its field name")?;
    Ok((name, filename, content_type))
}

pub fn model_from_multipart(
    headers: &HeaderMap,
    body: &Bytes,
) -> Result<String, crate::source::RouteError> {
    let form = parse_multipart(headers, body).map_err(|message| crate::source::RouteError {
        status: StatusCode::BAD_REQUEST,
        message,
    })?;
    form.text("model")
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_string)
        .ok_or(crate::source::RouteError {
            status: StatusCode::BAD_REQUEST,
            message: "audio transcription model is required in multipart form data",
        })
}

pub fn multipart_text_fields(form: &MultipartForm) -> HashMap<String, String> {
    form.parts
        .iter()
        .filter(|part| part.filename.is_none())
        .filter_map(|part| {
            std::str::from_utf8(&part.data)
                .ok()
                .map(|value| (part.name.clone(), value.to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ac_002_rewrite_model_field_preserves_multipart_bytes() {
        let boundary = "rewrite-audio-boundary";
        let headers = {
            let mut headers = HeaderMap::new();
            headers.insert(
                axum::http::header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}")
                    .parse()
                    .unwrap(),
            );
            headers
        };
        let body = Bytes::from_static(
            b"--rewrite-audio-boundary\r\nContent-Disposition: form-data; name=\"model\"\r\nX-Part: keep-this-header\r\n\r\n whisper-1 \r\n--rewrite-audio-boundary\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\nen\r\n--rewrite-audio-boundary\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nproduct names\r\n--rewrite-audio-boundary\r\nContent-Disposition: form-data; name=\"file\"; filename=\"sample.wav\"\r\nContent-Type: audio/wav\r\nX-File-Part: preserve\r\n\r\nRIFF\x00\xffWAVE\x01audio\r\n--rewrite-audio-boundary--\r\n",
        );
        let expected = Bytes::from_static(
            b"--rewrite-audio-boundary\r\nContent-Disposition: form-data; name=\"model\"\r\nX-Part: keep-this-header\r\n\r\ncmp:qwen-audio-3.0-asr-flash\r\n--rewrite-audio-boundary\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\nen\r\n--rewrite-audio-boundary\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nproduct names\r\n--rewrite-audio-boundary\r\nContent-Disposition: form-data; name=\"file\"; filename=\"sample.wav\"\r\nContent-Type: audio/wav\r\nX-File-Part: preserve\r\n\r\nRIFF\x00\xffWAVE\x01audio\r\n--rewrite-audio-boundary--\r\n",
        );

        let rewritten = rewrite_text_field(&headers, &body, "model", |value| {
            assert_eq!(value, " whisper-1 ");
            Some("cmp:qwen-audio-3.0-asr-flash".to_string())
        })
        .unwrap()
        .unwrap();
        assert_eq!(rewritten, expected);

        let form = parse_multipart(&headers, &rewritten).unwrap();
        assert_eq!(form.text("model"), Some("cmp:qwen-audio-3.0-asr-flash"));
        assert_eq!(form.text("language"), Some("en"));
        assert_eq!(form.text("prompt"), Some("product names"));
        assert_eq!(
            form.first("file").unwrap().data.as_ref(),
            b"RIFF\x00\xffWAVE\x01audio"
        );
    }

    #[test]
    fn ac_004_parses_multipart_audio_and_text_fields_without_reencoding_file_bytes() {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            "multipart/form-data; boundary=audio-boundary"
                .parse()
                .unwrap(),
        );
        let body = Bytes::from_static(
            b"--audio-boundary\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ncmp:qwen-audio-3.0-asr-flash\r\n--audio-boundary\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nteam names\r\n--audio-boundary\r\nContent-Disposition: form-data; name=\"file\"; filename=\"sample.wav\"\r\nContent-Type: audio/wav\r\n\r\nRIFF\x00\xffaudio\r\n--audio-boundary--\r\n",
        );
        let form = parse_multipart(&headers, &body).unwrap();
        assert_eq!(form.text("model"), Some("cmp:qwen-audio-3.0-asr-flash"));
        assert_eq!(form.text("prompt"), Some("team names"));
        let file = form.first("file").unwrap();
        assert_eq!(file.filename.as_deref(), Some("sample.wav"));
        assert_eq!(file.content_type.as_deref(), Some("audio/wav"));
        assert_eq!(file.data.as_ref(), b"RIFF\x00\xffaudio");
    }
}
