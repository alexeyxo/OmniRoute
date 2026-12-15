//! Incremental SSE framing for Responses and Fal sockets. Buffer only unfinished
//! lines and events. Frame boundaries may split CRLF or a UTF-8 code point.
use super::*;
use anyhow::ensure;
#[derive(Default)]
pub(crate) struct Events {
    line: Vec<u8>,
    cr: bool,
    name: Option<String>,
    data: Option<String>,
}

impl Events {
    fn line(&mut self, out: &mut Vec<(String, String)>) {
        let line = String::from_utf8_lossy(&self.line);
        if line.is_empty() {
            let name = self.name.take();
            if let Some(raw) = self.data.take() {
                out.push((name.unwrap_or_else(|| "message".into()), raw));
            }
        } else {
            let (field, value) = line.split_once(':').unwrap_or((&line, ""));
            let value = value.strip_prefix(' ').unwrap_or(value);
            match field {
                "event" => self.name = Some(value.to_owned()),
                "data" => {
                    if let Some(data) = &mut self.data {
                        data.push('\n');
                        data.push_str(value);
                    } else {
                        self.data = Some(value.to_owned());
                    }
                }
                _ => {}
            }
        }
        self.line.clear();
    }
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Result<Vec<(String, String)>> {
        let mut out = vec![];
        for &b in bytes {
            if std::mem::take(&mut self.cr) && b == b'\n' {
                continue;
            }
            if matches!(b, b'\r' | b'\n') {
                self.line(&mut out);
                self.cr = b == b'\r';
            } else {
                self.line.push(b);
            }
            ensure!(
                self.line.len() + self.data.as_ref().map_or(0, String::len) <= 8 * 1024 * 1024,
                "SSE event exceeds the stream buffer limit"
            );
        }
        Ok(out)
    }
    pub(crate) fn finish(&mut self) -> Result<()> {
        ensure!(
            self.line.is_empty() && self.data.is_none(),
            "Incomplete SSE event"
        );
        *self = Self::default();
        Ok(())
    }
}
#[test]
fn split_multiline_and_truncated_events() {
    let mut parser = Events::default();
    let mut out = vec![];
    for b in ": hi\r\nevent: step\r\ndata: мир\r\ndata: next\r\n\r\ndata: 42\n\n".as_bytes() {
        out.extend(parser.push(&[*b]).unwrap());
    }
    parser.finish().unwrap();
    assert_eq!(
        out,
        vec![
            ("step".into(), "мир\nnext".into()),
            ("message".into(), "42".into())
        ]
    );
    parser.push(b"data: unfinished\n").unwrap();
    assert!(parser.finish().is_err());
}
