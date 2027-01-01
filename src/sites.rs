//! Which sites nginx serves on a node, whoever set them up.
//!
//! Read only, and deliberately small: a site written by hand may hold
//! passwords, so only names, ports and certificate dates leave the node.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use crate::web::{self, Host};

const INTERVAL: Duration = Duration::from_secs(120);
/// An unchanged list is repeated, which keeps its date fresh.
const REPEAT: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Site {
    pub domain: String,
    pub file: String,
    /// Port of the app behind it on this node; 0 for redirects and files.
    pub port: u16,
    /// Certificate file; `None` without HTTPS.
    pub cert: Option<String>,
    pub cert_expires_at: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Inventory {
    pub sites: Vec<Site>,
    pub error: String,
}

/// Report the node's sites for as long as the agent runs.
pub async fn run(host: Host, reports: mpsc::UnboundedSender<Inventory>) {
    let mut last: Option<(Inventory, Instant)> = None;
    loop {
        if host.nginx.exists() {
            let now = scan(&host).await;
            let known = last
                .as_ref()
                .is_some_and(|(seen, at)| *seen == now && at.elapsed() < REPEAT);
            if !known {
                if reports.send(now.clone()).is_err() {
                    return;
                }
                last = Some((now, Instant::now()));
            }
        }
        tokio::time::sleep(INTERVAL).await;
    }
}

async fn scan(host: &Host) -> Inventory {
    let config = match web::nginx_config(host).await {
        Ok(config) => config,
        Err(e) => {
            return Inventory {
                sites: Vec::new(),
                error: web::plain(&e),
            }
        }
    };
    let mut sites = parse(&config);
    let mut dates: HashMap<String, String> = HashMap::new();
    for site in &mut sites {
        let Some(cert) = &site.cert else { continue };
        if !dates.contains_key(cert) {
            let date = web::expiry(std::path::Path::new(cert)).await;
            dates.insert(cert.clone(), date.unwrap_or_default());
        }
        site.cert_expires_at = dates[cert].clone();
    }
    Inventory {
        sites,
        error: String::new(),
    }
}

/// A directive with its words, and the directives inside its block.
#[derive(Debug, Default)]
struct Directive {
    words: Vec<String>,
    block: Vec<Directive>,
}

impl Directive {
    fn name(&self) -> &str {
        self.words.first().map(String::as_str).unwrap_or_default()
    }

    fn value(&self) -> &str {
        self.words.get(1).map(String::as_str).unwrap_or_default()
    }

    /// The first directive called `name` in here, at any depth.
    fn find(&self, name: &str) -> Option<&Directive> {
        self.block.iter().find_map(|d| {
            if d.name() == name {
                Some(d)
            } else {
                d.find(name)
            }
        })
    }

    fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Directive> {
        self.block.iter().filter(move |d| d.name() == name)
    }
}

/// Parse one configuration file. nginx accepted it already, so this does not
/// look for mistakes.
fn tree(text: &str) -> Directive {
    let mut stack = vec![Directive::default()];
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '#' if word.is_empty() => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
            }
            '\\' => {
                word.push(c);
                word.extend(chars.next());
            }
            '"' | '\'' if word.is_empty() => {
                while let Some(q) = chars.next() {
                    match q {
                        '\\' => word.extend(chars.next()),
                        q if q == c => break,
                        q => word.push(q),
                    }
                }
                words.push(std::mem::take(&mut word));
            }
            // `${name}` belongs to the word.
            '{' if word.ends_with('$') => {
                word.push(c);
                for c in chars.by_ref() {
                    word.push(c);
                    if c == '}' {
                        break;
                    }
                }
            }
            ';' | '{' | '}' => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
                let directive = Directive {
                    words: std::mem::take(&mut words),
                    block: Vec::new(),
                };
                if c == '{' {
                    stack.push(directive);
                    continue;
                }
                let inner = stack.last_mut().expect("the file itself stays");
                if !directive.words.is_empty() {
                    inner.block.push(directive);
                }
                if c == '}' && stack.len() > 1 {
                    let done = stack.pop().expect("checked");
                    stack.last_mut().expect("checked").block.push(done);
                }
            }
            c if c.is_whitespace() => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            c => word.push(c),
        }
    }
    stack.swap_remove(0)
}

fn local_port(address: &str) -> Option<u16> {
    let (host, port) = address.rsplit_once(':')?;
    if !matches!(host, "127.0.0.1" | "localhost" | "[::1]") {
        return None;
    }
    port.parse().ok()
}

/// One entry per name and file in `nginx -T` output.
fn parse(config: &str) -> Vec<Site> {
    let files: Vec<(&str, Directive)> = web::sections(config)
        .map(|(path, body)| (path, tree(body)))
        .collect();
    let upstreams: HashMap<&str, u16> = files
        .iter()
        .flat_map(|(_, file)| file.all("upstream"))
        .filter_map(|u| Some((u.value(), local_port(u.find("server")?.value())?)))
        .collect();
    let mut sites: BTreeMap<(String, String), Site> = BTreeMap::new();
    for (path, file) in &files {
        // A certificate outside the server blocks counts for all of them.
        let shared = file.all("ssl_certificate").next().map(Directive::value);
        for server in file.all("server") {
            let https = server
                .all("listen")
                .any(|l| l.words.iter().any(|w| w == "ssl"));
            let cert = server
                .all("ssl_certificate")
                .next()
                .map(Directive::value)
                .or(shared)
                .filter(|_| https)
                .map(str::to_string);
            let port = server.find("proxy_pass").and_then(|p| {
                let target = p.value().split_once("://")?.1;
                let target = target.split('/').next()?;
                upstreams.get(target).copied().or(local_port(target))
            });
            for name in server.all("server_name").flat_map(|n| &n.words[1..]) {
                // Catch-all and pattern names are not addresses.
                if name.is_empty() || name == "_" || name.starts_with('~') {
                    continue;
                }
                let domain = name.to_ascii_lowercase();
                let site = sites
                    .entry((domain.clone(), path.to_string()))
                    .or_insert_with(|| Site {
                        domain,
                        file: path.to_string(),
                        port: 0,
                        cert: None,
                        cert_expires_at: String::new(),
                    });
                // The HTTP and HTTPS blocks of a name are one site.
                if site.port == 0 {
                    site.port = port.unwrap_or_default();
                }
                if site.cert.is_none() {
                    site.cert.clone_from(&cert);
                }
            }
        }
    }
    sites.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_sites_the_way_they_are_written_by_hand() {
        let config = r#"# configuration file /etc/nginx/nginx.conf:
http { include /etc/nginx/sites-enabled/*; }
# configuration file /etc/nginx/sites-enabled/shop:
upstream shop_app {
    server 127.0.0.1:8010 max_fails=3;  # the app
}
ssl_certificate /certs/shared.pem;
server {
    listen 80;
    server_name shop.example.com WWW.shop.example.com;
    return 301 https://$host$request_uri;
}
server {
    listen [::]:443 ssl; # server_name commented.example.com;
    server_name shop.example.com;
    location ~ ^/a(b|c)$ { add_header X "a; } b"; proxy_pass http://shop_app; }
}
server { listen 443 ssl default_server; server_name _; return 444; }
# configuration file /etc/nginx/sites-enabled/turaes-app-blog.conf:
server {
    listen 443 ssl;
    server_name blog.example.com;
    ssl_certificate /certs/blog.pem;
    set $x "${host}"; set $y ${host}/a;
    location / { proxy_set_header Authorization "Basic secret"; proxy_pass http://127.0.0.1:9100/; }
}
server { listen 80; server_name far.example.com; location / { proxy_pass http://10.0.0.5:80; } }
"#;
        let found: Vec<_> = parse(config)
            .into_iter()
            .map(|s| {
                let file = s.file.rsplit('/').next().unwrap().to_string();
                (s.domain, file, s.port, s.cert)
            })
            .collect();
        let blog = "turaes-app-blog.conf";
        let site = |domain: &str, file: &str, port, cert: Option<&str>| {
            (
                domain.to_string(),
                file.to_string(),
                port,
                cert.map(str::to_string),
            )
        };
        assert_eq!(
            found,
            [
                site("blog.example.com", blog, 9100, Some("/certs/blog.pem")),
                site("far.example.com", blog, 0, None),
                site("shop.example.com", "shop", 8010, Some("/certs/shared.pem")),
                site("www.shop.example.com", "shop", 0, None),
            ]
        );
    }
}
