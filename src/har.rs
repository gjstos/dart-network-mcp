//! HAR 1.2 export, byte-for-byte what Dart `har_export.dart` + `_writeHarIncrementally` produce.
use base64::Engine;
use serde_json::{Map, Value, json};
use std::io::{self, Write};

/// One request with bodies as raw bytes; text/base64 conversion happens only on output.
#[derive(Clone, Debug, Default)]
pub struct ExportableRequest {
    pub vm_uri: String,
    pub request_id: String,
    pub isolate_id: String,
    pub method: String,
    pub uri: String,
    pub start_time: i64,
    pub end_time: Option<i64>,
    pub status_code: Option<i64>,
    pub reason_phrase: Option<String>,
    /// Ordered pairs: HAR and curl keep the order the store hands over.
    pub request_headers: Vec<(String, String)>,
    pub response_headers: Vec<(String, String)>,
    pub request_body: Option<Vec<u8>>,
    pub response_body: Option<Vec<u8>>,
    pub request_body_size: i64,
    pub response_body_size: i64,
    pub body_unavailable: bool,
    pub error: Option<String>,
}

pub fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Dart `utf8.decode` (strict): invalid bytes fail and a leading BOM is dropped.
pub fn dart_utf8_decode(bytes: &[u8]) -> Option<String> {
    let s = std::str::from_utf8(bytes).ok()?;
    Some(s.strip_prefix('\u{feff}').unwrap_or(s).to_string())
}

/// Days since 1970-01-01 to (year, month, day), proleptic Gregorian.
pub(crate) fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Dart `DateTime.toIso8601String()` for a UTC instant: 3 fraction digits, or 6 when micros are set.
pub fn iso8601_utc(micros: i64) -> String {
    let secs = micros.div_euclid(1_000_000);
    let sub = micros.rem_euclid(1_000_000);
    let (y, mo, d) = civil_from_days(secs.div_euclid(86_400));
    let tod = secs.rem_euclid(86_400);
    let frac = if sub % 1000 == 0 {
        format!("{:03}", sub / 1000)
    } else {
        format!("{sub:06}")
    };
    format!(
        "{y:04}-{mo:02}-{d:02}T{:02}:{:02}:{:02}.{frac}Z",
        tod / 3600,
        tod % 3600 / 60,
        tod % 60
    )
}

pub fn build_har(requests: &[ExportableRequest], version: &str) -> Value {
    json!({"log": {
        "version": "1.2",
        "creator": {"name": "dart-network-mcp", "version": version},
        "entries": requests.iter().map(har_entry).collect::<Vec<_>>(),
    }})
}

pub fn har_entry(r: &ExportableRequest) -> Value {
    let time_ms = r.end_time.map_or(0, |e| (e - r.start_time) / 1000);
    json!({
        "startedDateTime": iso8601_utc(r.start_time),
        "time": time_ms,
        "request": har_request(r),
        "response": har_response(r),
        "cache": {},
        "timings": {"blocked": -1, "dns": -1, "connect": -1, "ssl": -1, "send": 0, "wait": time_ms, "receive": 0},
    })
}

fn har_request(r: &ExportableRequest) -> Value {
    let mut o = Map::new();
    o.insert("method".into(), json!(r.method));
    o.insert("url".into(), json!(r.uri));
    o.insert("httpVersion".into(), json!("HTTP/1.1"));
    o.insert("headers".into(), har_headers(&r.request_headers));
    let query: Vec<Value> = query_parameters(&r.uri)
        .into_iter()
        .map(|(k, v)| json!({"name": k, "value": v}))
        .collect();
    o.insert("queryString".into(), Value::Array(query));
    if let Some(body) = &r.request_body {
        let (text, enc) = encode_body_text(body);
        let mut pd = Map::new();
        pd.insert("mimeType".into(), json!(mime_type(&r.request_headers)));
        if let Some(e) = enc {
            pd.insert("encoding".into(), json!(e));
        }
        pd.insert("text".into(), json!(text));
        o.insert("postData".into(), Value::Object(pd));
    }
    Value::Object(o)
}

fn har_response(r: &ExportableRequest) -> Value {
    json!({
        "status": r.status_code.unwrap_or(0),
        "statusText": r.reason_phrase.clone().unwrap_or_default(),
        "headers": har_headers(&r.response_headers),
        "content": har_content(r.response_body.as_deref(), &r.response_headers),
    })
}

fn har_headers(h: &[(String, String)]) -> Value {
    Value::Array(
        h.iter()
            .map(|(k, v)| json!({"name": k, "value": v}))
            .collect(),
    )
}

fn har_content(body: Option<&[u8]>, headers: &[(String, String)]) -> Value {
    let mime = mime_type(headers);
    let Some(body) = body else {
        return json!({"mimeType": mime, "size": 0});
    };
    let (text, enc) = encode_body_text(body);
    let mut o = Map::new();
    o.insert("mimeType".into(), json!(mime));
    o.insert("size".into(), json!(body.len()));
    if let Some(e) = enc {
        o.insert("encoding".into(), json!(e));
    }
    o.insert("text".into(), json!(text));
    Value::Object(o)
}

fn mime_type(headers: &[(String, String)]) -> String {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| v.clone())
        .unwrap_or_else(|| "application/octet-stream".into())
}

/// NUL bytes or invalid UTF-8 go out as base64, everything else as text.
fn encode_body_text(body: &[u8]) -> (String, Option<&'static str>) {
    if body.contains(&0) {
        return (b64(body), Some("base64"));
    }
    match dart_utf8_decode(body) {
        Some(t) => (t, None),
        None => (b64(body), Some("base64")),
    }
}

/// Dart `Uri.queryParameters`: form-style decoding, a repeated key keeps its first slot and the last value.
fn query_parameters(uri: &str) -> Vec<(String, String)> {
    let no_frag = uri.split('#').next().unwrap_or("");
    let Some((_, query)) = no_frag.split_once('?') else {
        return vec![];
    };
    let mut out: Vec<(String, String)> = vec![];
    for part in query.split('&') {
        let (k, v) = match part.find('=') {
            None if part.is_empty() => continue,
            None => (part, ""),
            Some(0) => continue,
            Some(i) => (&part[..i], &part[i + 1..]),
        };
        let (k, v) = (form_decode(k), form_decode(v));
        match out.iter_mut().find(|(ek, _)| *ek == k) {
            Some(e) => e.1 = v,
            None => out.push((k, v)),
        }
    }
    out
}

fn form_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() && hex(b[i + 1]).is_some() && hex(b[i + 2]).is_some() => {
                out.push(hex(b[i + 1]).unwrap() * 16 + hex(b[i + 2]).unwrap());
                i += 2;
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(c: u8) -> Option<u8> {
    (c as char).to_digit(16).map(|d| d as u8)
}

/// Pretty entry indented by `prefix` on every line, like Dart `_indented`.
pub(crate) fn indented(value: &Value, prefix: &str) -> String {
    let pretty = serde_json::to_string_pretty(value).unwrap_or_default();
    let mut out = String::with_capacity(pretty.len() + prefix.len() * 8);
    for (i, line) in pretty.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(prefix);
        out.push_str(line);
    }
    out
}

/// Streams a HAR file entry by entry; `finish` returns how many entries were written.
pub struct HarWriter<W: Write> {
    w: W,
    count: usize,
}

impl<W: Write> HarWriter<W> {
    pub fn begin(mut w: W, version: &str) -> io::Result<Self> {
        write!(
            w,
            "{{\n  \"log\": {{\n    \"version\": \"1.2\",\n    \"creator\": {{\n      \"name\": \"dart-network-mcp\",\n      \"version\": {}\n    }},\n    \"entries\": [",
            serde_json::to_string(version).unwrap()
        )?;
        Ok(HarWriter { w, count: 0 })
    }

    pub fn entry(&mut self, r: &ExportableRequest) -> io::Result<()> {
        self.w
            .write_all(if self.count > 0 { b",\n" } else { b"\n" })?;
        self.w
            .write_all(indented(&har_entry(r), "      ").as_bytes())?;
        self.count += 1;
        Ok(())
    }

    pub fn finish(mut self) -> io::Result<(usize, W)> {
        self.w.write_all(if self.count > 0 {
            b"\n    ]\n  }\n}\n"
        } else {
            b"]\n  }\n}\n"
        })?;
        Ok((self.count, self.w))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req() -> ExportableRequest {
        ExportableRequest {
            method: "POST".into(),
            uri: "https://e.com/a?x=1&x=2&y&z=a+b%20c#f".into(),
            start_time: 1_700_000_000_123_456,
            end_time: Some(1_700_000_000_623_456),
            status_code: Some(200),
            reason_phrase: Some("OK".into()),
            request_headers: vec![("Content-Type".into(), "application/json".into())],
            request_body: Some(b"{\"a\":1}".to_vec()),
            response_body: Some(vec![0xff, 0xfe]),
            ..Default::default()
        }
    }

    #[test]
    fn iso_matches_dart() {
        assert_eq!(
            iso8601_utc(1_700_000_000_123_456),
            "2023-11-14T22:13:20.123456Z"
        );
        assert_eq!(
            iso8601_utc(1_700_000_000_123_000),
            "2023-11-14T22:13:20.123Z"
        );
        assert_eq!(iso8601_utc(0), "1970-01-01T00:00:00.000Z");
    }

    #[test]
    fn query_follows_dart_rules() {
        let q = query_parameters("http://a/b?x=1&x=2&&=3&y&z=a+b%20c#f");
        assert_eq!(
            q,
            vec![
                ("x".into(), "2".into()),
                ("y".into(), "".into()),
                ("z".into(), "a b c".into())
            ]
        );
    }

    #[test]
    fn entry_shape() {
        let e = har_entry(&req());
        assert_eq!(e["time"], 500);
        assert_eq!(e["request"]["postData"]["mimeType"], "application/json");
        assert!(e["request"]["postData"].get("encoding").is_none());
        assert_eq!(e["response"]["content"]["encoding"], "base64");
        assert_eq!(e["response"]["content"]["size"], 2);
        assert_eq!(
            e["response"]["content"]["mimeType"],
            "application/octet-stream"
        );
        assert_eq!(e["timings"]["wait"], 500);
    }

    #[test]
    fn utf8_bom_is_dropped_like_dart() {
        assert_eq!(dart_utf8_decode(&[0xef, 0xbb, 0xbf, 0x41]).unwrap(), "A");
        assert!(dart_utf8_decode(&[0xff]).is_none());
    }

    #[test]
    fn writer_matches_pretty_build() {
        let rs = vec![req(), req()];
        let mut w = HarWriter::begin(Vec::new(), "0.1.0").unwrap();
        for r in &rs {
            w.entry(r).unwrap();
        }
        let (n, buf) = w.finish().unwrap();
        assert_eq!(n, 2);
        let text = String::from_utf8(buf).unwrap();
        let parsed: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed, build_har(&rs, "0.1.0"));
        assert_eq!(text, serde_json::to_string_pretty(&parsed).unwrap() + "\n");
    }

    #[test]
    fn empty_writer_matches_pretty_build() {
        let (n, buf) = HarWriter::begin(Vec::new(), "0.1.0")
            .unwrap()
            .finish()
            .unwrap();
        assert_eq!(n, 0);
        let text = String::from_utf8(buf).unwrap();
        assert_eq!(
            text,
            serde_json::to_string_pretty(&build_har(&[], "0.1.0")).unwrap() + "\n"
        );
    }
}
