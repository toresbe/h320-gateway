//! SIP message parsing and serialisation (RFC 3261 section 7).
//!
//! This is a deliberately small parser. It keeps headers as name/value
//! strings in arrival order, understands the compact header forms, and
//! offers helpers for the few structured headers a user agent needs (Via,
//! CSeq, name-addr with tags, and digest challenges).

use std::fmt;

/// A parse failure. The datagram is dropped by the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError(pub &'static str);

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SIP parse error: {}", self.0)
    }
}

impl std::error::Error for ParseError {}

/// The first line of a SIP message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartLine {
    Request { method: String, uri: String },
    Response { code: u16, reason: String },
}

/// A SIP request or response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub start: StartLine,
    /// Headers in order, with names in their canonical long form.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Expand compact header names (RFC 3261 section 7.3.3) and normalise case
/// for the headers this crate looks up, so lookups can compare exactly.
fn canonical_name(name: &str) -> String {
    let long = match name.to_ascii_lowercase().as_str() {
        "i" | "call-id" => "Call-ID",
        "m" | "contact" => "Contact",
        "f" | "from" => "From",
        "t" | "to" => "To",
        "v" | "via" => "Via",
        "l" | "content-length" => "Content-Length",
        "c" | "content-type" => "Content-Type",
        "k" | "supported" => "Supported",
        "s" | "subject" => "Subject",
        "cseq" => "CSeq",
        "www-authenticate" => "WWW-Authenticate",
        "proxy-authenticate" => "Proxy-Authenticate",
        "authorization" => "Authorization",
        "proxy-authorization" => "Proxy-Authorization",
        "record-route" => "Record-Route",
        "route" => "Route",
        "expires" => "Expires",
        "max-forwards" => "Max-Forwards",
        "allow" => "Allow",
        "user-agent" => "User-Agent",
        _ => return name.to_string(),
    };
    long.to_string()
}

/// Headers whose values may be comma-joined lists of separate entries.
fn is_list_header(name: &str) -> bool {
    matches!(name, "Via" | "Route" | "Record-Route" | "Contact")
}

impl Message {
    pub fn request(method: &str, uri: &str) -> Self {
        Message {
            start: StartLine::Request {
                method: method.to_string(),
                uri: uri.to_string(),
            },
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn response(code: u16, reason: &str) -> Self {
        Message {
            start: StartLine::Response {
                code,
                reason: reason.to_string(),
            },
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn parse(data: &[u8]) -> Result<Self, ParseError> {
        let split = find_subslice(data, b"\r\n\r\n").ok_or(ParseError("no end of headers"))?;
        let head =
            std::str::from_utf8(&data[..split]).map_err(|_| ParseError("headers not UTF-8"))?;
        let rest = &data[split + 4..];

        let mut lines = Vec::<String>::new();
        for line in head.split("\r\n") {
            // Header folding: continuation lines start with whitespace.
            if line.starts_with([' ', '\t']) {
                if let Some(last) = lines.last_mut() {
                    last.push(' ');
                    last.push_str(line.trim());
                    continue;
                }
            }
            lines.push(line.to_string());
        }
        let first = lines.first().ok_or(ParseError("empty message"))?;
        let start = if let Some(status) = first.strip_prefix("SIP/2.0 ") {
            let (code, reason) = status.split_once(' ').unwrap_or((status, ""));
            let code = code.parse().map_err(|_| ParseError("bad status code"))?;
            StartLine::Response {
                code,
                reason: reason.to_string(),
            }
        } else {
            let mut parts = first.split(' ');
            let method = parts.next().ok_or(ParseError("no method"))?;
            let uri = parts.next().ok_or(ParseError("no request URI"))?;
            if parts.next() != Some("SIP/2.0") {
                return Err(ParseError("bad request line"));
            }
            StartLine::Request {
                method: method.to_string(),
                uri: uri.to_string(),
            }
        };

        let mut headers = Vec::new();
        for line in &lines[1..] {
            let (name, value) = line
                .split_once(':')
                .ok_or(ParseError("header without colon"))?;
            let name = canonical_name(name.trim());
            let value = value.trim();
            if is_list_header(&name) {
                for item in split_list(value) {
                    headers.push((name.clone(), item));
                }
            } else {
                headers.push((name, value.to_string()));
            }
        }

        let mut msg = Message {
            start,
            headers,
            body: Vec::new(),
        };
        let len = match msg.header("Content-Length") {
            Some(l) => l
                .parse::<usize>()
                .map_err(|_| ParseError("bad Content-Length"))?,
            None => rest.len(),
        };
        if len > rest.len() {
            return Err(ParseError("body shorter than Content-Length"));
        }
        msg.body = rest[..len].to_vec();
        Ok(msg)
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = String::new();
        match &self.start {
            StartLine::Request { method, uri } => {
                out.push_str(&format!("{method} {uri} SIP/2.0\r\n"));
            }
            StartLine::Response { code, reason } => {
                out.push_str(&format!("SIP/2.0 {code} {reason}\r\n"));
            }
        }
        for (name, value) in &self.headers {
            if name == "Content-Length" {
                continue;
            }
            out.push_str(&format!("{name}: {value}\r\n"));
        }
        out.push_str(&format!("Content-Length: {}\r\n\r\n", self.body.len()));
        let mut bytes = out.into_bytes();
        bytes.extend_from_slice(&self.body);
        bytes
    }

    pub fn method(&self) -> Option<&str> {
        match &self.start {
            StartLine::Request { method, .. } => Some(method),
            StartLine::Response { .. } => None,
        }
    }

    pub fn uri(&self) -> Option<&str> {
        match &self.start {
            StartLine::Request { uri, .. } => Some(uri),
            StartLine::Response { .. } => None,
        }
    }

    pub fn status(&self) -> Option<u16> {
        match &self.start {
            StartLine::Response { code, .. } => Some(*code),
            StartLine::Request { .. } => None,
        }
    }

    /// First value of a header. `name` must be the canonical long form.
    pub fn header(&self, name: &str) -> Option<&str> {
        let name = canonical_name(name);
        self.headers
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn headers_named<'a>(&'a self, name: &str) -> impl Iterator<Item = &'a str> + 'a {
        let name = canonical_name(name);
        self.headers
            .iter()
            .filter(move |(n, _)| *n == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn add_header(&mut self, name: &str, value: impl Into<String>) -> &mut Self {
        self.headers.push((canonical_name(name), value.into()));
        self
    }

    pub fn set_header(&mut self, name: &str, value: impl Into<String>) -> &mut Self {
        let name = canonical_name(name);
        self.headers.retain(|(n, _)| *n != name);
        self.headers.push((name, value.into()));
        self
    }

    pub fn remove_header(&mut self, name: &str) {
        let name = canonical_name(name);
        self.headers.retain(|(n, _)| *n != name);
    }

    pub fn set_body(&mut self, content_type: &str, body: Vec<u8>) {
        self.set_header("Content-Type", content_type);
        self.body = body;
    }

    pub fn call_id(&self) -> Option<&str> {
        self.header("Call-ID")
    }

    pub fn cseq(&self) -> Option<(u32, String)> {
        let v = self.header("CSeq")?;
        let (n, m) = v.split_once(char::is_whitespace)?;
        Some((n.trim().parse().ok()?, m.trim().to_string()))
    }

    /// The branch parameter of the top Via.
    pub fn top_branch(&self) -> Option<String> {
        param(self.header("Via")?, "branch")
    }

    pub fn from_tag(&self) -> Option<String> {
        param(self.header("From")?, "tag")
    }

    pub fn to_tag(&self) -> Option<String> {
        param(self.header("To")?, "tag")
    }

    /// Copy the headers a response must echo from its request
    /// (RFC 3261 section 8.2.6.2).
    pub fn response_to(req: &Message, code: u16, reason: &str) -> Message {
        let mut resp = Message::response(code, reason);
        for (n, v) in &req.headers {
            if matches!(n.as_str(), "Via" | "From" | "To" | "Call-ID" | "CSeq")
                || (n == "Record-Route" && (101..300).contains(&code))
            {
                resp.headers.push((n.clone(), v.clone()));
            }
        }
        resp
    }
}

fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Split a header value on commas that are not inside quotes or `<...>`.
pub fn split_list(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let (mut quoted, mut angle) = (false, false);
    for c in value.chars() {
        match c {
            '"' => quoted = !quoted,
            '<' if !quoted => angle = true,
            '>' if !quoted => angle = false,
            ',' if !quoted && !angle => {
                out.push(cur.trim().to_string());
                cur.clear();
                continue;
            }
            _ => {}
        }
        cur.push(c);
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

/// A `;name=value` header parameter, looked up outside any `<...>` URI.
pub fn param(value: &str, name: &str) -> Option<String> {
    let after_uri = match value.rfind('>') {
        Some(i) => &value[i + 1..],
        None => value,
    };
    for p in after_uri.split(';').skip(1) {
        let (k, v) = p.split_once('=').unwrap_or((p, ""));
        if k.trim().eq_ignore_ascii_case(name) {
            return Some(v.trim().trim_matches('"').to_string());
        }
    }
    None
}

/// The URI inside a name-addr (`"Name" <sip:x@y>;tag=1`) or a bare addr-spec.
pub fn addr_uri(value: &str) -> &str {
    if let (Some(a), Some(b)) = (value.find('<'), value.find('>')) {
        if a < b {
            return &value[a + 1..b];
        }
    }
    value.split(';').next().unwrap_or(value).trim()
}

/// The user part of a SIP URI (`sip:200@host` gives `200`).
pub fn uri_user(uri: &str) -> Option<&str> {
    let rest = uri.split_once(':')?.1;
    let (user, _) = rest.split_once('@')?;
    Some(user.split(';').next().unwrap_or(user))
}

/// Parse `Digest k=v, k="v"` into its scheme and parameters.
pub fn parse_challenge(value: &str) -> Option<(String, Vec<(String, String)>)> {
    let (scheme, rest) = value.trim().split_once(char::is_whitespace)?;
    let params = split_list(rest)
        .into_iter()
        .filter_map(|p| {
            let (k, v) = p.split_once('=')?;
            Some((
                k.trim().to_ascii_lowercase(),
                v.trim().trim_matches('"').to_string(),
            ))
        })
        .collect();
    Some((scheme.to_string(), params))
}

#[cfg(test)]
mod tests {
    use super::*;

    const INVITE: &[u8] = b"INVITE sip:100@10.0.0.2:5060 SIP/2.0\r\n\
v: SIP/2.0/UDP 10.0.0.1:5060;rport;branch=z9hG4bKabc, SIP/2.0/UDP 10.0.0.9;branch=z9hG4bKdef\r\n\
f: \"Alice, A\" <sip:200@asterisk>;tag=xyz\r\n\
t: <sip:100@asterisk>\r\n\
i: call-1@host\r\n\
CSeq: 102 INVITE\r\n\
Contact: <sip:asterisk@10.0.0.1:5060>\r\n\
Subject: folded\r\n  header\r\n\
l: 4\r\n\r\nv=0\r\nignored";

    #[test]
    fn parses_compact_and_lists() {
        let m = Message::parse(INVITE).unwrap();
        assert_eq!(m.method(), Some("INVITE"));
        assert_eq!(m.headers_named("Via").count(), 2);
        assert_eq!(m.top_branch().as_deref(), Some("z9hG4bKabc"));
        assert_eq!(m.from_tag().as_deref(), Some("xyz"));
        assert_eq!(m.to_tag(), None);
        assert_eq!(m.cseq(), Some((102, "INVITE".into())));
        assert_eq!(m.header("Subject"), Some("folded header"));
        assert_eq!(m.body, b"v=0\r");
        assert_eq!(addr_uri(m.header("From").unwrap()), "sip:200@asterisk");
        assert_eq!(uri_user("sip:200@asterisk;transport=udp"), Some("200"));
    }

    #[test]
    fn round_trips() {
        let m = Message::parse(INVITE).unwrap();
        let again = Message::parse(&m.to_bytes()).unwrap();
        assert_eq!(m, again);
    }

    #[test]
    fn response_copies_dialog_headers() {
        let req = Message::parse(INVITE).unwrap();
        let resp = Message::response_to(&req, 180, "Ringing");
        assert_eq!(resp.headers_named("Via").count(), 2);
        assert_eq!(resp.call_id(), Some("call-1@host"));
        let parsed = Message::parse(&resp.to_bytes()).unwrap();
        assert_eq!(parsed.status(), Some(180));
    }

    #[test]
    fn parses_digest_challenge() {
        let (scheme, p) = parse_challenge(
            r#"Digest realm="asterisk",nonce="1712:abc",opaque="x",algorithm=MD5,qop="auth""#,
        )
        .unwrap();
        assert_eq!(scheme, "Digest");
        assert!(p.contains(&("nonce".into(), "1712:abc".into())));
        assert!(p.contains(&("qop".into(), "auth".into())));
    }
}
