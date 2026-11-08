use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

pub struct Config {
    pub url: String,
    pub user: Option<String>,
    pub pass: Option<String>,
    pub client: reqwest::blocking::Client,
    pub reader: reqwest::blocking::Client,
}

pub struct Entry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: u64,
}

fn percent_decode(text: &str) -> String {
    let mut bytes = Vec::new();
    let mut source = text.as_bytes().iter();
    while let Some(&c) = source.next() {
        if c == b'%' {
            if let (Some(&high), Some(&low)) = (source.next(), source.next()) {
                if let Ok(pair) = String::from_utf8(vec![high, low]) {
                    if let Ok(byte) = u8::from_str_radix(&pair, 16) {
                        bytes.push(byte);
                        continue;
                    }
                }
            }
        }
        bytes.push(c);
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn tag_content(segment: &str, tag: &str) -> Option<String> {
    let opening = format!("<{tag}");
    let closing = format!("</{tag}>");
    let start = segment.find(&opening)?;
    let after = start + segment[start..].find('>')? + 1;
    let end = after + segment[after..].find(&closing)?;
    Some(segment[after..end].trim().to_string())
}

fn seconds_of(raw: &str) -> u64 {
    if raw.is_empty() {
        return 0;
    }
    chrono::DateTime::parse_from_rfc2822(raw)
        .map(|stamp| stamp.timestamp().max(0) as u64)
        .unwrap_or(0)
}

impl Config {
    pub fn address_of(&self, path: &str) -> String {
        let mut url = self.url.trim_end_matches('/').to_string();
        let wanted = path.trim_start_matches(['/', '\\']);
        if !wanted.is_empty() {
            url.push('/');
            url.push_str(&wanted.replace('\\', "/"));
        }
        url
    }
}

pub fn client(
    connect: Option<Duration>,
    silence: Option<Duration>,
) -> Result<reqwest::blocking::Client, String> {
    let mut builder = reqwest::blocking::Client::builder()
        .pool_max_idle_per_host(10)
        .timeout(silence);
    if let Some(d) = connect {
        builder = builder.connect_timeout(d);
    }
    builder.build().map_err(|e| e.to_string())
}

fn authorised(
    request: reqwest::blocking::RequestBuilder,
    cfg: &Config,
) -> reqwest::blocking::RequestBuilder {
    match (&cfg.user, &cfg.pass) {
        (Some(user), Some(pass)) if !user.is_empty() => request.basic_auth(user, Some(pass)),
        (Some(user), None) if !user.is_empty() => request.basic_auth(user, None::<&str>),
        _ => request,
    }
}

fn method(name: &[u8]) -> Result<reqwest::Method, String> {
    reqwest::Method::from_bytes(name).map_err(|e| e.to_string())
}

pub fn list(cfg: &Config, path: &str) -> Result<Vec<Entry>, String> {
    let url = cfg.address_of(path);
    let mut response = authorised(
        cfg.reader
            .request(method(b"PROPFIND")?, &url)
            .header("Depth", "1")
            .header("Content-Type", "application/xml"),
        cfg,
    )
    .send()
    .map_err(|e| format!("PROPFIND failed: {e}"))?;

    let status = response.status();
    if !status.is_success() {
        return Err(format!("the server answered {status}"));
    }
    let mut answer = Vec::new();
    std::io::Read::read_to_end(&mut response, &mut answer)
        .map_err(|e| format!("could not read the answer: {e}"))?;
    let body = String::from_utf8_lossy(&answer)
        .replace("<D:", "<")
        .replace("<d:", "<")
        .replace("</D:", "</")
        .replace("</d:", "</");

    let here = reqwest::Url::parse(&url)
        .map(|parsed| percent_decode(parsed.path()))
        .unwrap_or_else(|_| percent_decode(&url));
    let here = here.trim_end_matches('/').to_string();

    let mut found = Vec::new();
    for segment in body.split("</response>") {
        if !segment.contains("<href") {
            continue;
        }
        let Some(href) = tag_content(segment, "href") else {
            continue;
        };
        if href.is_empty() {
            continue;
        }
        let decoded = reqwest::Url::parse(&href)
            .map(|parsed| percent_decode(parsed.path()))
            .unwrap_or_else(|_| percent_decode(&href));
        let trimmed = decoded.trim_end_matches('/');
        let is_dir = segment.contains("<collection>")
            || segment.contains("<collection/>")
            || segment.contains("<collection ");
        if trimmed == here {
            if !is_dir {
                return Err(format!("{path} is a file, not a folder"));
            }
            continue;
        }
        let name = trimmed.rsplit('/').next().unwrap_or_default().to_string();
        if name.is_empty() {
            continue;
        }
        let modified = seconds_of(&tag_content(segment, "getlastmodified").unwrap_or_default());
        let size = if is_dir {
            0
        } else {
            tag_content(segment, "getcontentlength")
                .and_then(|text| text.parse().ok())
                .unwrap_or(0)
        };
        found.push(Entry {
            name,
            is_dir,
            size,
            modified,
        });
    }
    Ok(found)
}

pub fn read(cfg: &Config, path: &str) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let url = cfg.address_of(path);
    let mut response = authorised(cfg.reader.get(&url), cfg)
        .send()
        .map_err(|e| format!("GET failed: {e}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("the server answered {status}"));
    }
    let mut body = Vec::new();
    response
        .read_to_end(&mut body)
        .map_err(|e| format!("could not read the file: {e}"))?;
    Ok(body)
}

pub fn open_read(cfg: &Config, path: &str) -> Result<reqwest::blocking::Response, String> {
    let url = cfg.address_of(path);
    let response = authorised(cfg.reader.get(&url), cfg)
        .send()
        .map_err(|e| format!("GET failed: {e}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("the server answered {status}"));
    }
    Ok(response)
}

pub fn open_write(
    cfg: &Config,
    path: &str,
) -> Result<(Sending, std::thread::JoinHandle<Result<(), String>>), String> {
    let url = cfg.address_of(path);
    let user = cfg.user.clone();
    let pass = cfg.pass.clone();
    let (tx, rx) = std::sync::mpsc::sync_channel::<Option<Vec<u8>>>(4);
    let abandoned = Arc::new(AtomicBool::new(false));
    let noticed = abandoned.clone();
    let client = cfg.client.clone();
    let sending = std::thread::spawn(move || {
        let body = reqwest::blocking::Body::new(Piped {
            rx,
            abandoned: noticed,
            held: Vec::new(),
            at: 0,
        });
        let mut request = client.put(&url).body(body);
        if let Some(user) = user {
            request = request.basic_auth(user, pass);
        }
        let response = request.send().map_err(|e| format!("PUT failed: {e}"))?;
        let status = response.status();
        if status.is_success() {
            Ok(())
        } else {
            Err(format!("the server answered {status}"))
        }
    });
    Ok((
        Sending {
            tx: Some(tx),
            abandoned,
        },
        sending,
    ))
}

pub struct Sending {
    tx: Option<std::sync::mpsc::SyncSender<Option<Vec<u8>>>>,
    abandoned: Arc<AtomicBool>,
}

impl Sending {
    pub fn put(&mut self, bytes: &[u8]) -> Result<(), String> {
        match self.tx.as_ref() {
            Some(tx) => tx
                .send(Some(bytes.to_vec()))
                .map_err(|_| "the upload stopped".to_string()),
            None => Err("the upload is already finished".to_string()),
        }
    }

    pub fn done(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(None);
        }
    }

    pub fn abort(&mut self) {
        self.abandoned.store(true, Ordering::Relaxed);
        self.tx = None;
    }
}

struct Piped {
    rx: std::sync::mpsc::Receiver<Option<Vec<u8>>>,
    abandoned: Arc<AtomicBool>,
    held: Vec<u8>,
    at: usize,
}

impl std::io::Read for Piped {
    fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
        while self.at == self.held.len() {
            match self.rx.recv() {
                Ok(Some(next)) => {
                    self.held = next;
                    self.at = 0;
                }
                Ok(None) => return Ok(0),
                Err(_) => break,
            }
        }
        if self.at == self.held.len() || self.abandoned.load(Ordering::Relaxed) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "the upload was abandoned",
            ));
        }
        let giving = (self.held.len() - self.at).min(into.len());
        into[..giving].copy_from_slice(&self.held[self.at..self.at + giving]);
        self.at += giving;
        Ok(giving)
    }
}

pub fn write(cfg: &Config, path: &str, bytes: Vec<u8>) -> Result<(), String> {
    let url = cfg.address_of(path);
    let response = authorised(cfg.client.put(&url).body(bytes), cfg)
        .send()
        .map_err(|e| format!("PUT failed: {e}"))?;
    let status = response.status();
    if status.is_success() {
        Ok(())
    } else {
        Err(format!("the server answered {status}"))
    }
}

pub fn create_dir(cfg: &Config, path: &str) -> Result<(), String> {
    let url = cfg.address_of(path);
    let response = authorised(cfg.client.request(method(b"MKCOL")?, &url), cfg)
        .send()
        .map_err(|e| format!("MKCOL failed: {e}"))?;
    let status = response.status();
    if status.is_success() {
        Ok(())
    } else {
        Err(format!("the server answered {status}"))
    }
}

pub fn remove(cfg: &Config, path: &str) -> Result<(), String> {
    let url = cfg.address_of(path);
    let response = authorised(cfg.client.delete(&url), cfg)
        .send()
        .map_err(|e| format!("DELETE failed: {e}"))?;
    let status = response.status();
    if status.is_success() || status.as_u16() == 404 {
        Ok(())
    } else {
        Err(format!("the server answered {status}"))
    }
}

pub fn copy_within(cfg: &Config, from: &str, to: &str) -> Result<(), String> {
    let source = cfg.address_of(from);
    let target = cfg.address_of(to);
    let response = authorised(
        cfg.client
            .request(method(b"COPY")?, &source)
            .header("Destination", target)
            .header("Overwrite", "T"),
        cfg,
    )
    .send()
    .map_err(|e| format!("COPY failed: {e}"))?;
    let status = response.status();
    if status.is_success() {
        Ok(())
    } else {
        Err(format!("the server answered {status}"))
    }
}

pub fn rename(cfg: &Config, from: &str, to: &str) -> Result<(), String> {
    let source = cfg.address_of(from);
    let target = cfg.address_of(to);
    let response = authorised(
        cfg.client
            .request(method(b"MOVE")?, &source)
            .header("Destination", target)
            .header("Overwrite", "T"),
        cfg,
    )
    .send()
    .map_err(|e| format!("MOVE failed: {e}"))?;
    let status = response.status();
    if status.is_success() {
        Ok(())
    } else {
        Err(format!("the server answered {status}"))
    }
}
