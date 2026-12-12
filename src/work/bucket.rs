// The swarm's storage: a very small S3 client, only what the swarm needs.
// Requests are path-style (ENDPOINT/BUCKET/KEY) and signed with SigV4 (the
// signer is Bedrock's, api/bedrock.rs). Everything else is built on two
// conditional writes:
//   put(key, body, Cond::Absent)      succeeds only if nobody has written the key
//   put(key, body, Cond::Match(tag))  succeeds only if the key still has that version
// Both give None when someone else got there first.
//
//   CLAUDE_JR_SWARM_S3       the address, e.g. http://127.0.0.1:9100
//   CLAUDE_JR_SWARM_BUCKET   the bucket
//   AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY (AWS_SESSION_TOKEN), AWS_REGION (us-east-1)

use crate::api::bedrock::{Keys, hash};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub struct Bucket {
    endpoint: String,
    name: String,
    keys: Keys,
    http: ureq::Agent,
    /// How many requests this process has made.
    pub requests: AtomicU64,
}

/// What a write asks of the object already there.
pub enum Cond<'a> {
    /// Nothing: write whatever is there.
    Any,
    /// That there is none (If-None-Match: *).
    Absent,
    /// That it is still this version (If-Match: tag).
    Match(&'a str),
}

pub struct Object {
    pub body: Vec<u8>,
    pub etag: String,
    /// How long ago it was written, by the store's own clock (its Date
    /// against the object's Last-Modified), when it said both.
    pub age: Option<f64>,
}

/// A listing: each key with when it was last written, and the store's own
/// clock at the time (seconds since 1970).
pub struct Listing {
    pub objects: Vec<(String, f64)>,
    pub clock: f64,
}

type Reply = (u16, Vec<(String, String)>, Vec<u8>);

impl Bucket {
    pub fn from_env() -> Result<Bucket, String> {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        let endpoint = var("CLAUDE_JR_SWARM_S3").ok_or("set CLAUDE_JR_SWARM_S3 to the bucket's address")?;
        let name = var("CLAUDE_JR_SWARM_BUCKET").ok_or("set CLAUDE_JR_SWARM_BUCKET to the bucket's name")?;
        let (Some(id), Some(secret)) = (var("AWS_ACCESS_KEY_ID"), var("AWS_SECRET_ACCESS_KEY")) else {
            return Err("the bucket needs AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY".into());
        };
        let region = var("AWS_REGION").unwrap_or_else(|| "us-east-1".into());
        Ok(Bucket::new(&endpoint, &name, Keys { id, secret, session: var("AWS_SESSION_TOKEN"), region }))
    }

    pub fn new(endpoint: &str, name: &str, keys: Keys) -> Bucket {
        let http = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_global(Some(Duration::from_secs(60)))
            .build()
            .into();
        let endpoint = endpoint.trim_end_matches('/').to_string();
        Bucket { endpoint, name: name.into(), keys, http, requests: AtomicU64::new(0) }
    }

    /// One request; tried again once if the connection fails. A conditional
    /// write is tried again only if it never left (see `unsent`): one that may
    /// have landed with only its reply lost would, sent again, fail its own
    /// condition and read as a lost race.
    fn call(
        &self,
        method: &str,
        key: &str,
        query: &str,
        body: &[u8],
        headers: &[(&str, &str)],
    ) -> Result<Reply, String> {
        let mut url = format!("{}/{}", self.endpoint, encode(&self.name, false));
        if !key.is_empty() {
            url = format!("{url}/{}", encode(key, true));
        }
        if !query.is_empty() {
            url = format!("{url}?{query}");
        }
        let digest = hash(body).map_err(|e| e.to_string())?;
        self.requests.fetch_add(1, Ordering::Relaxed);
        let conditional = headers.iter().any(|(n, _)| n.starts_with("if-"));
        let mut last = String::new();
        for attempt in 0..2 {
            let signed = self.keys.sign_as("s3", method, &url, &digest, SystemTime::now());
            let mut req = ureq::http::Request::builder().method(method).uri(&url);
            for (name, value) in headers.iter().copied().chain(signed.iter().map(|(n, v)| (*n, v.as_str()))) {
                req = req.header(name, value);
            }
            // A GET goes without a body at all.
            let sent = match method {
                "PUT" => req.body(body).map(|r| self.http.run(r)),
                _ => req.body(()).map(|r| self.http.run(r)),
            };
            match sent.map_err(|e| e.to_string())? {
                Ok(mut res) => {
                    let status = res.status().as_u16();
                    let headers = res
                        .headers()
                        .iter()
                        .map(|(n, v)| (n.as_str().to_string(), String::from_utf8_lossy(v.as_bytes()).into_owned()))
                        .collect();
                    let body = res.body_mut().with_config().limit(64 << 20).read_to_vec().map_err(|e| e.to_string())?;
                    return Ok((status, headers, body));
                }
                Err(e) => {
                    last = format!("{method} {url}: {e}");
                    if attempt == 0 && conditional && !unsent(&e) {
                        break;
                    }
                }
            }
        }
        Err(last)
    }

    /// Writes the object. Its new version tag, or None if the condition
    /// failed (someone else wrote first).
    pub fn put(&self, key: &str, body: &[u8], cond: Cond) -> Result<Option<String>, String> {
        let headers: &[(&str, &str)] = match cond {
            Cond::Any => &[],
            Cond::Absent => &[("if-none-match", "*")],
            Cond::Match(tag) => &[("if-match", tag)],
        };
        let (status, h, data) = self.call("PUT", key, "", body, headers)?;
        match status {
            200 | 201 => Ok(Some(header(&h, "etag").unwrap_or_default().to_string())),
            409 | 412 => Ok(None),
            _ => Err(refused("PUT", key, status, &data)),
        }
    }

    /// The object, or None if there is no such key.
    pub fn get(&self, key: &str) -> Result<Option<Object>, String> {
        let (status, h, body) = self.call("GET", key, "", b"", &[])?;
        match status {
            200 => {
                let at = |name| header(&h, name).and_then(when);
                let age = at("date").zip(at("last-modified")).map(|(now, then)| now - then);
                Ok(Some(Object { body, etag: header(&h, "etag").unwrap_or_default().into(), age }))
            }
            404 => Ok(None),
            _ => Err(refused("GET", key, status, &body)),
        }
    }

    /// Every key under `prefix`, a thousand a page, with the store's clock.
    pub fn list(&self, prefix: &str) -> Result<Listing, String> {
        let mut out = Listing { objects: Vec::new(), clock: 0.0 };
        let mut token: Option<String> = None;
        loop {
            let mut query = format!("list-type=2&max-keys=1000&prefix={}", encode(prefix, false));
            if let Some(t) = &token {
                query = format!("continuation-token={}&{query}", encode(t, false));
            }
            let (status, h, data) = self.call("GET", "", &query, b"", &[])?;
            if status != 200 {
                return Err(refused("listing", prefix, status, &data));
            }
            out.clock = header(&h, "date").and_then(when).unwrap_or(out.clock);
            let page = String::from_utf8_lossy(&data);
            out.objects.extend(contents(&page));
            token = tag(&page, "NextContinuationToken").map(unescape);
            if tag(&page, "IsTruncated") != Some("true") || token.is_none() {
                return Ok(out);
            }
        }
    }

    /// Every key under `prefix`.
    pub fn keys(&self, prefix: &str) -> Result<Vec<String>, String> {
        Ok(self.list(prefix)?.objects.into_iter().map(|(k, _)| k).collect())
    }
}

/// Whether the request failed before any of it reached the store (no
/// address, no connection), so sending it again cannot apply it twice.
fn unsent(e: &ureq::Error) -> bool {
    use std::io::ErrorKind::*;
    use ureq::{Error, Timeout};
    match e {
        Error::HostNotFound | Error::ConnectionFailed => true,
        Error::Timeout(t) => matches!(t, Timeout::Resolve | Timeout::Connect),
        Error::Io(io) => {
            matches!(io.kind(), ConnectionRefused | HostUnreachable | NetworkUnreachable | AddrNotAvailable)
        }
        _ => false,
    }
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

fn refused(what: &str, key: &str, status: u16, body: &[u8]) -> String {
    let said: String = String::from_utf8_lossy(body).chars().take(200).collect();
    format!("the bucket refused {what} {key}: {status} {}", said.trim())
}

/// Percent-encoding as AWS signs it: everything but letters, digits and
/// -_.~ (and / in a key's path).
pub fn encode(text: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) || (keep_slash && b == b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The text of the first <name>...</name> in `xml`.
fn tag<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&format!("</{name}>"))?;
    Some(&xml[start..start + end])
}

/// Each <Contents> of a ListObjectsV2 page: its key and when it was written.
/// (Text inside can't hold a '<': the store escapes it.)
fn contents(xml: &str) -> Vec<(String, f64)> {
    xml.split("<Contents>")
        .skip(1)
        .filter_map(|c| {
            let c = &c[..c.find("</Contents>")?];
            Some((unescape(tag(c, "Key")?), tag(c, "LastModified").and_then(when).unwrap_or(0.0)))
        })
        .collect()
}

/// XML's five escapes and numbered characters, undone.
fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(end) = rest.find(';') else { break };
        let named = match &rest[1..end] {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            n => match n.strip_prefix("#x").or_else(|| n.strip_prefix("#X")) {
                Some(hex) => u32::from_str_radix(hex, 16).ok().and_then(char::from_u32),
                None => n.strip_prefix('#').and_then(|d| d.parse().ok()).and_then(char::from_u32),
            },
        };
        match named {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Days from 1970-01-01 to a date (the inverse of prompt::civil_from_days).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Seconds since 1970 from either form the store writes a time in:
/// "2026-12-12T10:00:00.000Z" (a listing) or "Sat, 12 Dec 2026 10:00:00 GMT" (a header).
pub fn when(text: &str) -> Option<f64> {
    let text = text.trim();
    let iso = text.split_once('T').filter(|_| !text.contains(','));
    let (y, mo, d, clock) = if let Some((date, time)) = iso {
        let mut p = date.split('-').map(|n| n.parse::<i64>().ok());
        (p.next()??, p.next()?? as u32, p.next()?? as u32, time.trim_end_matches('Z'))
    } else {
        let mut p = text.split_whitespace().skip(1);
        let d = p.next()?.parse::<u32>().ok()?;
        const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
        let month = p.next()?;
        let mo = MONTHS.iter().position(|m| *m == month)? as u32 + 1;
        (p.next()?.parse().ok()?, mo, d, p.next()?)
    };
    let mut t = clock.split(':');
    let (h, mi) = (t.next()?.parse::<f64>().ok()?, t.next()?.parse::<f64>().ok()?);
    let s = t.next()?.parse::<f64>().ok()?;
    Some(days_from_civil(y, mo, d) as f64 * 86_400.0 + h * 3600.0 + mi * 60.0 + s)
}

/// Now, in seconds since 1970, by this machine's clock.
pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_keys_and_pages_are_read_from_the_stores_xml() {
        assert_eq!(when("1970-01-01T00:00:00.000Z"), Some(0.0));
        assert_eq!(when("2013-05-24T00:00:00Z"), Some(1_369_353_600.0));
        assert_eq!(when("2013-05-24T00:00:01.500Z"), Some(1_369_353_601.5));
        assert_eq!(when("Fri, 24 May 2013 00:00:00 GMT"), Some(1_369_353_600.0));
        assert_eq!(when("Mon, 29 Feb 2016 12:30:05 GMT"), when("2016-02-29T12:30:05Z"));
        assert_eq!(when("nonsense"), None);
        assert_eq!(unescape("a&amp;b &lt;c&gt; &quot;&apos; &#65;&#x42; & ;"), "a&b <c> \"' AB & ;");
        assert_eq!(encode("jobs/a b/ü+=", true), "jobs/a%20b/%C3%BC%2B%3D");
        assert_eq!(encode("jobs/", false), "jobs%2F");
        let page = "<?xml version=\"1.0\"?><ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
            <IsTruncated>true</IsTruncated><Contents><Key>jobs/j/claims/a&amp;b</Key>\
            <LastModified>2013-05-24T00:00:10.000Z</LastModified><ETag>&quot;x&quot;</ETag></Contents>\
            <Contents><Key>jobs/j/claims/c</Key><LastModified>2013-05-24T00:00:00.000Z</LastModified></Contents>\
            <NextContinuationToken>t+1/=</NextContinuationToken></ListBucketResult>";
        assert_eq!(
            contents(page),
            [("jobs/j/claims/a&b".to_string(), 1_369_353_610.0), ("jobs/j/claims/c".to_string(), 1_369_353_600.0)]
        );
        assert_eq!(tag(page, "IsTruncated"), Some("true"));
        assert_eq!(tag(page, "NextContinuationToken"), Some("t+1/="));
        assert!(contents("<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>").is_empty());
    }

    /// A store that takes each request in full, applies it, and drops the
    /// first connection without a reply; later ones get `status`.
    fn dropping_store(status: u16) -> (String, std::sync::Arc<AtomicU64>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = std::sync::Arc::new(AtomicU64::new(0));
        let count = seen.clone();
        std::thread::spawn(move || {
            for mut conn in listener.incoming().flatten() {
                let mut reader = BufReader::new(conn.try_clone().unwrap());
                let mut length = 0;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h.trim().is_empty() {
                        break;
                    }
                    if let Some((_, v)) = h.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("content-length")) {
                        length = v.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                let _ = reader.read_exact(&mut body);
                if count.fetch_add(1, Ordering::SeqCst) > 0 {
                    let reply = format!(
                        "HTTP/1.1 {status} X\r\netag: \"v9\"\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    );
                    let _ = conn.write_all(reply.as_bytes());
                }
            }
        });
        (url, seen)
    }

    #[test]
    fn a_conditional_write_whose_reply_is_lost_is_not_sent_again() {
        let keys = || Keys { id: "AKID".into(), secret: "secret".into(), session: None, region: "us-east-1".into() };
        // The write landed but its reply was lost: sending it again would get
        // 412 and read as someone else having written first.
        for cond in [Cond::Match("\"v7\""), Cond::Absent] {
            let (url, seen) = dropping_store(412);
            let bucket = Bucket::new(&url, "bucket", keys());
            assert!(bucket.put("jobs/j/budget.json", b"{}", cond).is_err());
            assert_eq!(seen.load(Ordering::SeqCst), 1);
        }
        // An unconditional write, like a read, is safe to send again.
        let (url, seen) = dropping_store(200);
        let bucket = Bucket::new(&url, "bucket", keys());
        assert_eq!(bucket.put("k", b"{}", Cond::Any).unwrap().as_deref(), Some("\"v9\""));
        assert_eq!(seen.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_conditional_write_that_never_reached_the_store_is_sent_again() {
        use std::io::{Error as Io, ErrorKind};
        use ureq::{Error, Timeout};
        // Nothing left this machine: safe to send once more.
        for e in [
            Error::Io(Io::from(ErrorKind::ConnectionRefused)),
            Error::HostNotFound,
            Error::ConnectionFailed,
            Error::Timeout(Timeout::Connect),
        ] {
            assert!(unsent(&e), "{e}");
        }
        // The request may have landed: sent again it would fail its condition.
        for e in [
            Error::Io(Io::from(ErrorKind::ConnectionReset)),
            Error::Io(Io::from(ErrorKind::UnexpectedEof)),
            Error::Timeout(Timeout::RecvResponse),
            Error::Timeout(Timeout::Global),
        ] {
            assert!(!unsent(&e), "{e}");
        }
    }
}
