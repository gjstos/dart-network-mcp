//! curl command in Chrome "Copy as cURL (bash)" style; port of Dart `curl_export.dart`.
use crate::har::{ExportableRequest, dart_utf8_decode};

pub fn build_curl(
    r: &ExportableRequest,
    include_body: bool,
    include_headers: bool,
    drop_noise_headers: bool,
    multiline: bool,
) -> String {
    let mut parts: Vec<String> = vec![quote(&r.uri)];
    let body = r
        .request_body
        .as_deref()
        .filter(|b| include_body && !b.is_empty());
    let has_body = body.is_some();
    let method = r.method.to_uppercase();
    if method == "HEAD" {
        parts.push("--head".into());
    } else if !(method == "GET" && !has_body) && !(method == "POST" && has_body) {
        parts.push(format!("-X {}", quote(&method)));
    }
    if include_headers {
        for (k, v) in &r.request_headers {
            if drop_noise_headers && is_noise(k) {
                continue;
            }
            parts.push(format!("-H {}", quote(&format!("{k}: {v}"))));
        }
    }
    if let Some(b) = body {
        parts.push(data_flag(b));
    }
    if accepts_compression(&r.request_headers) {
        parts.push("--compressed".into());
    }
    format!(
        "curl {}",
        parts.join(if multiline { " \\\n  " } else { " " })
    )
}

fn is_noise(name: &str) -> bool {
    let l = name.to_lowercase();
    l.starts_with("sec-")
        || matches!(
            l.as_str(),
            "content-length"
                | "host"
                | "connection"
                | "user-agent"
                | "accept-encoding"
                | "accept-language"
        )
}

fn accepts_compression(headers: &[(String, String)]) -> bool {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("accept-encoding"))
        .is_some_and(|(_, v)| {
            ["gzip", "br", "deflate", "zstd"]
                .iter()
                .any(|t| v.contains(t))
        })
}

fn data_flag(body: &[u8]) -> String {
    match dart_utf8_decode(body) {
        Some(text) => format!("--data-raw {}", quote(&text)),
        None => format!("--data-binary {}", ansi_c(body)),
    }
}

fn quote(value: &str) -> String {
    if value.chars().any(|c| (c as u32) < 0x20 || c as u32 == 0x7f) {
        return ansi_c(value.as_bytes());
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Bash `$'...'`: printable ASCII passes through, everything else is `\xNN`.
fn ansi_c(bytes: &[u8]) -> String {
    let mut out = String::from("$'");
    for &b in bytes {
        match b {
            0x27 => out.push_str("\\'"),
            0x5c => out.push_str("\\\\"),
            0x0a => out.push_str("\\n"),
            0x0d => out.push_str("\\r"),
            0x09 => out.push_str("\\t"),
            0x20..0x7f => out.push(b as char),
            _ => out.push_str(&format!("\\x{b:02x}")),
        }
    }
    out.push('\'');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(method: &str, body: Option<&[u8]>) -> ExportableRequest {
        ExportableRequest {
            method: method.into(),
            uri: "https://e.com/a".into(),
            request_headers: vec![
                ("accept-encoding".into(), "gzip, br".into()),
                ("x-a".into(), "it's".into()),
                ("sec-ch-ua".into(), "v".into()),
            ],
            request_body: body.map(|b| b.to_vec()),
            ..Default::default()
        }
    }

    #[test]
    fn get_multiline_full() {
        let c = build_curl(&req("GET", None), true, true, false, true);
        assert_eq!(
            c,
            "curl 'https://e.com/a' \\\n  -H 'accept-encoding: gzip, br' \\\n  -H 'x-a: it'\\''s' \\\n  -H 'sec-ch-ua: v' \\\n  --compressed"
        );
    }

    #[test]
    fn post_body_no_x_flag_and_noise_dropped() {
        let c = build_curl(&req("POST", Some(b"{\"a\":1}")), true, true, true, false);
        assert_eq!(
            c,
            "curl 'https://e.com/a' -H 'x-a: it'\\''s' --data-raw '{\"a\":1}' --compressed"
        );
    }

    #[test]
    fn put_gets_x_and_head_gets_flag() {
        assert!(
            build_curl(&req("put", Some(b"x")), true, false, false, false).contains("-X 'PUT'")
        );
        assert!(build_curl(&req("HEAD", None), true, false, false, false).contains("--head"));
        assert!(
            build_curl(&req("GET", Some(b"x")), true, false, false, false).contains("-X 'GET'")
        );
    }

    #[test]
    fn binary_body_uses_ansi_c() {
        let c = build_curl(
            &req("POST", Some(&[0xff, b'a', b'\n'])),
            true,
            false,
            false,
            false,
        );
        assert!(c.contains("--data-binary $'\\xffa\\n'"), "{c}");
    }

    #[test]
    fn control_char_text_uses_ansi_c() {
        let c = build_curl(&req("POST", Some(b"a\tb")), true, false, false, false);
        assert!(c.contains("--data-raw $'a\\tb'"), "{c}");
    }
}
