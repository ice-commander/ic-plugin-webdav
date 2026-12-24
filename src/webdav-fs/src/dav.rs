use ic_plugin_connection::Entry;
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use reqwest::blocking::Response;
use reqwest::{StatusCode, Url};
use roxmltree::{Document, Node};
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

const KEPT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~')
    .remove(b'/');

fn percent_decode(text: &str) -> String {
    percent_decode_str(text).decode_utf8_lossy().into_owned()
}

fn path_of(href: &str) -> String {
    let path = Url::parse(href)
        .map(|parsed| percent_decode(parsed.path()))
        .unwrap_or_else(|_| percent_decode(href));
    path.trim_end_matches('/').to_string()
}

fn tagged<'a, 'input: 'a>(
    within: Node<'a, 'input>,
    tag: &'a str,
) -> impl Iterator<Item = Node<'a, 'input>> + 'a {
    within
        .descendants()
        .filter(move |node| node.tag_name().name() == tag)
}

fn tag_content<'a>(within: Node<'a, '_>, tag: &'a str) -> Option<&'a str> {
    tagged(within, tag)
        .filter_map(|node| node.text())
        .map(str::trim)
        .find(|text| !text.is_empty())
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
        let path = if cfg!(windows) {
            path.replace('\\', "/")
        } else {
            path.to_string()
        };
        let wanted = path.trim_matches('/');
        if !wanted.is_empty() {
            url.push('/');
            url.extend(utf8_percent_encode(wanted, KEPT));
        }
        url
    }
}

fn builder(connect: Option<Duration>) -> reqwest::blocking::ClientBuilder {
    let builder = reqwest::blocking::Client::builder().pool_max_idle_per_host(10);
    match connect {
        Some(d) => builder.connect_timeout(d),
        None => builder,
    }
}

pub fn client(connect: Option<Duration>) -> Result<reqwest::blocking::Client, String> {
    builder(connect)
        .timeout(None)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())
}

pub fn reader(
    connect: Option<Duration>,
    silence: Option<Duration>,
) -> Result<reqwest::blocking::Client, String> {
    builder(connect)
        .timeout(silence)
        .build()
        .map_err(|e| e.to_string())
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

fn method(name: &str) -> Result<reqwest::Method, String> {
    reqwest::Method::from_bytes(name.as_bytes()).map_err(|e| e.to_string())
}

fn moved_to(response: &Response) -> Option<Url> {
    if !response.status().is_redirection() {
        return None;
    }
    let location = response.headers().get(reqwest::header::LOCATION)?;
    response.url().join(location.to_str().ok()?).ok()
}

fn wants_a_slash(response: &Response) -> bool {
    moved_to(response).is_some_and(|moved| {
        let asked = percent_decode(response.url().path());
        percent_decode(moved.path()) == format!("{asked}/")
    })
}

fn ask(
    cfg: &Config,
    name: &str,
    path: &str,
    destination: Option<&str>,
) -> Result<Response, String> {
    let method = method(name)?;
    let send = |url: &str| {
        let mut request = cfg.client.request(method.clone(), url);
        if let Some(to) = destination {
            request = request
                .header("Destination", cfg.address_of(to))
                .header("Overwrite", "T");
        }
        authorised(request, cfg)
            .send()
            .map_err(|e| format!("{name} failed: {e}"))
    };
    let url = cfg.address_of(path);
    let response = send(&url)?;
    if wants_a_slash(&response) {
        return send(&format!("{url}/"));
    }
    Ok(response)
}

fn judged(response: Response) -> Result<(), String> {
    let status = response.status();
    if status == StatusCode::MULTI_STATUS {
        return each_judged(&response.text().map_err(|e| e.to_string())?);
    }
    if status.is_success() {
        return Ok(());
    }
    Err(match moved_to(&response) {
        Some(moved) => format!("the server moved it to {moved}"),
        None => format!("the server answered {status}"),
    })
}

fn each_judged(answer: &str) -> Result<(), String> {
    let document = Document::parse(answer).map_err(|e| e.to_string())?;
    for part in tagged(document.root_element(), "response") {
        let status = tag_content(part, "status").unwrap_or_default();
        let code = status.split_whitespace().nth(1).unwrap_or_default();
        if !code.starts_with('2') {
            let href = tag_content(part, "href").unwrap_or_default();
            return Err(format!("{}: {status}", path_of(href)));
        }
    }
    Ok(())
}

pub fn list(cfg: &Config, path: &str) -> Result<Vec<Entry>, String> {
    let url = Url::parse(&format!("{}/", cfg.address_of(path))).map_err(|e| e.to_string())?;
    let mut response = authorised(
        cfg.reader
            .request(method("PROPFIND")?, url.clone())
            .header("Depth", "1")
            .header("Content-Type", "application/xml"),
        cfg,
    )
    .send()
    .map_err(|e| format!("PROPFIND failed: {e}"))?;

    let arrived = response.url();
    if (arrived.origin(), arrived.path()) != (url.origin(), url.path()) {
        return Err(format!("the server moved it to {arrived}"));
    }
    let status = response.status();
    if !status.is_success() {
        return Err(format!("the server answered {status}"));
    }
    let mut answer = Vec::new();
    std::io::Read::read_to_end(&mut response, &mut answer)
        .map_err(|e| format!("could not read the answer: {e}"))?;
    let answer = String::from_utf8_lossy(&answer);
    let document =
        Document::parse(&answer).map_err(|e| format!("the answer is not a listing: {e}"))?;
    let listing = document.root_element();
    if listing.tag_name().name() != "multistatus" {
        return Err("the answer is not a listing".to_string());
    }

    let here = path_of(url.as_str());
    let mut found = Vec::new();
    for part in tagged(listing, "response") {
        let Some(href) = tag_content(part, "href") else {
            continue;
        };
        let at = path_of(href);
        let is_dir =
            tagged(part, "resourcetype").any(|kind| tagged(kind, "collection").next().is_some());
        if at == here {
            if !is_dir {
                return Err(format!("{path} is a file, not a folder"));
            }
            continue;
        }
        let name = at.rsplit('/').next().unwrap_or_default().to_string();
        if name.is_empty() {
            continue;
        }
        let modified = seconds_of(tag_content(part, "getlastmodified").unwrap_or_default());
        let size = if is_dir {
            0
        } else {
            tag_content(part, "getcontentlength")
                .and_then(|text| text.parse().ok())
                .unwrap_or(0)
        };
        found.push(Entry {
            name,
            is_dir,
            size,
            modified,
            ..Entry::default()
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
        judged(request.send().map_err(|e| format!("PUT failed: {e}"))?)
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
    judged(response)
}

pub fn create_dir(cfg: &Config, path: &str) -> Result<(), String> {
    judged(ask(cfg, "MKCOL", path, None)?)
}

pub fn remove(cfg: &Config, path: &str) -> Result<(), String> {
    let response = ask(cfg, "DELETE", path, None)?;
    if response.status() == StatusCode::NOT_FOUND {
        return Ok(());
    }
    judged(response)
}

pub fn copy_within(cfg: &Config, from: &str, to: &str) -> Result<(), String> {
    judged(ask(cfg, "COPY", from, Some(to))?)
}

pub fn rename(cfg: &Config, from: &str, to: &str) -> Result<(), String> {
    judged(ask(cfg, "MOVE", from, Some(to))?)
}
