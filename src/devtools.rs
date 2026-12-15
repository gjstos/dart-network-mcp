//! DevTools network snapshot; port of Dart `devtools_export.dart` + `_writeDevToolsIncrementally`.
use crate::har::ExportableRequest;
use serde_json::{Value, json};
use std::io::{self, Write};

pub fn devtools_request(r: &ExportableRequest) -> Value {
    let mut o = serde_json::Map::new();
    o.insert("id".into(), json!(r.request_id));
    o.insert("method".into(), json!(r.method));
    o.insert("uri".into(), json!(r.uri));
    o.insert("startTime".into(), json!(r.start_time));
    o.insert("endTime".into(), json!(r.end_time));
    if let Some(b) = &r.request_body {
        o.insert("requestBody".into(), json!(b));
    }
    if let Some(b) = &r.response_body {
        o.insert("responseBody".into(), json!(b));
    }
    Value::Object(o)
}

pub fn build_devtools_snapshot(
    requests: &[ExportableRequest],
    version: &str,
    is_flutter_app: bool,
) -> Value {
    json!({
        "devToolsSnapshot": true,
        "devToolsVersion": format!("dart-network-mcp/{version}"),
        "activeScreenId": "network",
        "connectedApp": {
            "isFlutterApp": is_flutter_app,
            "isProfileBuild": false,
            "isDartWebApp": false,
            "isRunningOnDartVM": true,
        },
        "network": {
            "httpRequestData": requests.iter().map(|r| json!({"request": devtools_request(r)})).collect::<Vec<_>>(),
            "selectedRequestId": null,
            "socketData": [],
            "webSocketData": [],
            "timelineMicrosOffset": 0,
        },
    })
}

/// Streams the snapshot; bodies are int arrays (one number per line, as Dart's indenting encoder prints them).
pub struct DevToolsWriter<W: Write> {
    w: W,
    count: usize,
}

impl<W: Write> DevToolsWriter<W> {
    pub fn begin(mut w: W, version: &str, is_flutter_app: bool) -> io::Result<Self> {
        write!(
            w,
            "{{\n  \"devToolsSnapshot\": true,\n  \"devToolsVersion\": {},\n  \"activeScreenId\": \"network\",\n  \"connectedApp\": {{\n    \"isFlutterApp\": {is_flutter_app},\n    \"isProfileBuild\": false,\n    \"isDartWebApp\": false,\n    \"isRunningOnDartVM\": true\n  }},\n  \"network\": {{\n    \"httpRequestData\": [",
            serde_json::to_string(&format!("dart-network-mcp/{version}")).unwrap()
        )?;
        Ok(DevToolsWriter { w, count: 0 })
    }

    pub fn entry(&mut self, r: &ExportableRequest) -> io::Result<()> {
        self.w
            .write_all(if self.count > 0 { b",\n" } else { b"\n" })?;
        let j = |s: &str| serde_json::to_string(s).unwrap();
        write!(
            self.w,
            "      {{\n        \"request\": {{\n          \"id\": {},\n          \"method\": {},\n          \"uri\": {},\n          \"startTime\": {},\n          \"endTime\": {}",
            j(&r.request_id),
            j(&r.method),
            j(&r.uri),
            r.start_time,
            r.end_time.map_or("null".to_string(), |e| e.to_string())
        )?;
        for (key, body) in [
            ("requestBody", &r.request_body),
            ("responseBody", &r.response_body),
        ] {
            if let Some(b) = body {
                write!(self.w, ",\n          \"{key}\": ")?;
                self.write_bytes(b)?;
            }
        }
        self.w.write_all(b"\n        }\n      }")?;
        self.count += 1;
        Ok(())
    }

    fn write_bytes(&mut self, b: &[u8]) -> io::Result<()> {
        if b.is_empty() {
            return self.w.write_all(b"[]");
        }
        self.w.write_all(b"[")?;
        for (i, byte) in b.iter().enumerate() {
            write!(
                self.w,
                "{}\n            {byte}",
                if i > 0 { "," } else { "" }
            )?;
        }
        self.w.write_all(b"\n          ]")
    }

    pub fn finish(mut self) -> io::Result<(usize, W)> {
        write!(
            self.w,
            "{}],\n    \"selectedRequestId\": null,\n    \"socketData\": [],\n    \"webSocketData\": [],\n    \"timelineMicrosOffset\": 0\n  }}\n}}\n",
            if self.count > 0 { "\n    " } else { "" }
        )?;
        Ok((self.count, self.w))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(rb: Option<&[u8]>, sb: Option<&[u8]>) -> ExportableRequest {
        ExportableRequest {
            request_id: "1".into(),
            method: "GET".into(),
            uri: "https://e.com/".into(),
            start_time: 10,
            end_time: None,
            request_body: rb.map(|b| b.to_vec()),
            response_body: sb.map(|b| b.to_vec()),
            ..Default::default()
        }
    }

    #[test]
    fn body_is_int_list() {
        let v = devtools_request(&req(None, Some(b"{}")));
        assert_eq!(v["responseBody"], json!([123, 125]));
        assert!(v.get("requestBody").is_none());
        assert!(v["endTime"].is_null());
    }

    #[test]
    fn writer_matches_pretty_build() {
        for flutter in [true, false] {
            let rs = vec![
                req(Some(b"ab"), Some(b"")),
                req(None, None),
                req(None, Some(&[0, 255])),
            ];
            let mut w = DevToolsWriter::begin(Vec::new(), "0.1.0", flutter).unwrap();
            for r in &rs {
                w.entry(r).unwrap();
            }
            let (n, buf) = w.finish().unwrap();
            assert_eq!(n, 3);
            let text = String::from_utf8(buf).unwrap();
            let expected =
                serde_json::to_string_pretty(&build_devtools_snapshot(&rs, "0.1.0", flutter))
                    .unwrap()
                    + "\n";
            assert_eq!(text, expected);
        }
    }

    #[test]
    fn empty_writer_matches_pretty_build() {
        let (_, buf) = DevToolsWriter::begin(Vec::new(), "0.1.0", false)
            .unwrap()
            .finish()
            .unwrap();
        let expected = serde_json::to_string_pretty(&build_devtools_snapshot(&[], "0.1.0", false))
            .unwrap()
            + "\n";
        assert_eq!(String::from_utf8(buf).unwrap(), expected);
    }
}
