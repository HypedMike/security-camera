//! A small client of the Gemini API (`generateContent`), used to word the
//! daily message.
//!
//! The key is sent in a header, not in the URL, so it can't end up in an
//! error message or a log.

use std::fmt;
use std::time::Duration;

use serde::Deserialize;
use serde_json::json;

/// The Gemini API, without the model.
pub const API: &str = "https://generativelanguage.googleapis.com/v1beta";

/// A Gemini model and the key to use it.
#[derive(Clone)]
pub struct Client {
    key: String,
    model: String,
    api: String,
}

// not derived: the key must never be printed
impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("model", &self.model)
            .field("key", &"<hidden>")
            .finish()
    }
}

impl Client {
    /// A client for `model` (e.g. "gemini-2.5-flash", with or without the
    /// "models/" prefix). `None` if the key or the model is empty.
    pub fn new(key: &str, model: &str) -> Option<Client> {
        let (key, model) = (key.trim(), model.trim());
        let model = model.strip_prefix("models/").unwrap_or(model);
        if key.is_empty() || model.is_empty() {
            return None;
        }
        Some(Client {
            key: key.to_owned(),
            model: model.to_owned(),
            api: API.to_owned(),
        })
    }

    /// Talks to `api` instead of Google, for the tests.
    pub fn with_api(mut self, api: &str) -> Client {
        self.api = api.trim_end_matches('/').to_owned();
        self
    }

    /// The text the model answers to `prompt`, following `system`.
    pub fn generate(
        &self,
        system: &str,
        prompt: &str,
        timeout: Duration,
    ) -> Result<String, String> {
        let url = format!("{}/models/{}:generateContent", self.api, self.model);
        let agent = ureq::AgentBuilder::new().timeout(timeout).build();
        let body = json!({
            "systemInstruction": {"parts": [{"text": system}]},
            "contents": [{"role": "user", "parts": [{"text": prompt}]}],
        });
        let resp = match agent
            .post(&url)
            .set("x-goog-api-key", &self.key)
            .send_json(body)
        {
            Ok(r) => r,
            Err(ureq::Error::Status(code, r)) => {
                let body: String = r
                    .into_string()
                    .unwrap_or_default()
                    .chars()
                    .take(256)
                    .collect();
                return Err(format!("gemini: status {code}: {body}"));
            }
            Err(e) => return Err(format!("gemini: {e}")),
        };
        #[derive(Deserialize)]
        struct Data {
            #[serde(default)]
            candidates: Vec<Candidate>,
        }
        #[derive(Deserialize)]
        struct Candidate {
            #[serde(default)]
            content: Content,
            #[serde(default, rename = "finishReason")]
            finish_reason: String,
        }
        #[derive(Deserialize, Default)]
        struct Content {
            #[serde(default)]
            parts: Vec<Part>,
        }
        #[derive(Deserialize)]
        struct Part {
            #[serde(default)]
            text: String,
        }
        let data: Data = resp.into_json().map_err(|e| format!("gemini: {e}"))?;
        let Some(c) = data.candidates.into_iter().next() else {
            return Err("gemini: no answer".into());
        };
        let text: String = c.content.parts.iter().map(|p| p.text.as_str()).collect();
        let text = text.trim();
        if text.is_empty() {
            return Err(format!("gemini: empty answer ({})", c.finish_reason));
        }
        Ok(text.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    /// Answers one request with `body` and sends its head (request line and
    /// headers) and body on the channel.
    fn server(body: &'static str) -> (String, mpsc::Receiver<(String, String)>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut data = Vec::new();
            let mut buf = [0u8; 4096];
            let (head, len) = loop {
                let n = conn.read(&mut buf).unwrap();
                data.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&data).into_owned();
                if let Some((head, _)) = text.split_once("\r\n\r\n") {
                    let len = head
                        .lines()
                        .find_map(|l| {
                            l.to_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse().unwrap())
                        })
                        .unwrap_or(0usize);
                    break (head.to_owned(), len);
                }
            };
            let start = head.len() + 4;
            while data.len() < start + len {
                let n = conn.read(&mut buf).unwrap();
                data.extend_from_slice(&buf[..n]);
            }
            let sent = String::from_utf8_lossy(&data[start..start + len]).into_owned();
            let _ = write!(
                conn,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = tx.send((head, sent));
        });
        (url, rx)
    }

    #[test]
    fn the_key_goes_in_a_header_not_in_the_url() {
        let (url, rx) = server(r#"{"candidates":[{"content":{"parts":[{"text":" hi "}]}}]}"#);
        let c = Client::new(" secret ", " models/gemini-x ")
            .unwrap()
            .with_api(&url);
        let got = c
            .generate("be nice", "say hi", Duration::from_secs(5))
            .unwrap();
        assert_eq!(got, "hi");
        let (head, body) = rx.recv().unwrap();
        let request_line = head.lines().next().unwrap();
        assert_eq!(
            request_line,
            "POST /models/gemini-x:generateContent HTTP/1.1"
        );
        assert!(
            head.to_lowercase().contains("x-goog-api-key: secret"),
            "{head}"
        );
        assert!(!request_line.contains("secret"));
        assert!(
            body.contains("be nice") && body.contains("say hi"),
            "{body}"
        );
        assert!(!body.contains("secret"));
    }

    #[test]
    fn needs_a_key_and_a_model() {
        assert!(Client::new("", "m").is_none());
        assert!(Client::new("k", "  ").is_none());
        assert!(Client::new("k", "models/").is_none());
    }
}
