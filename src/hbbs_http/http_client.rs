use hbb_common::{
    anyhow::anyhow,
    async_recursion::async_recursion,
    bail,
    config::{Config, Socks5Server},
    log::{self, info},
    tls::{
        get_cached_tls_accept_invalid_cert, get_cached_tls_type, install_crypto_provider, is_plain,
        upsert_tls_cache, TlsType,
    },
    tokio, ResultType,
};
use reqwest::{
    blocking::Client as SyncClient,
    dns::{Addrs, Name, Resolve, Resolving},
    Client as AsyncClient,
};
use std::sync::Arc;
use url::{Position, Url};

const PROXY_UNREADABLE: &str =
    "The proxy address can't be read. It has to look like socks5://host:1080 or http://host:3128";

#[cfg(not(test))]
fn configured_proxy() -> Option<Socks5Server> {
    Config::get_socks()
}

/// The tests share one configuration, and some only store a proxy while others
/// make requests. So a proxy counts only in a test with a process of its own.
#[cfg(test)]
fn configured_proxy() -> Option<Socks5Server> {
    std::env::var_os(tests::OWN_PROCESS)?;
    Config::get_socks()
}

/// The configured proxy for reqwest, which looks its name up for every
/// connection. No error or log text here holds the configured value: a user
/// name and a password can be anywhere in it.
struct HttpProxy {
    proxy: reqwest::Proxy,
    names: Arc<ProxyNames>,
}

impl HttpProxy {
    /// Reads the value as `hbb_common::proxy` does: without a scheme it is
    /// socks5, and the user name and password beside it go before its own.
    ///
    /// reqwest connects directly, without an error, when it can't parse the
    /// proxy's address. So nothing goes to it but a plain host and port.
    fn from_conf(conf: &Socks5Server) -> ResultType<Self> {
        let url = match Url::parse(&conf.proxy) {
            Ok(url) if url.has_host() => url,
            _ if conf.proxy.contains("://") => bail!(PROXY_UNREADABLE),
            _ => Url::parse(&format!("socks5://{}", conf.proxy))
                .map_err(|_| anyhow!(PROXY_UNREADABLE))?,
        };
        // The "host" is the user name when the password holds a "/", "?" or "#"
        if url[Position::AfterPort..].contains('@') {
            bail!(PROXY_UNREADABLE);
        }
        let default_port = match url.scheme() {
            "http" => 80,
            "https" => 443,
            "socks5" => 1080,
            _ => bail!("The proxy can't be used: only http, https and socks5 proxies work"),
        };
        // Only the host of an http address comes out of the parser as a name
        // DNS knows, also for a name like bücher.example
        let host = Url::parse(&format!("http://{}", url.host_str().unwrap_or_default()))
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
            .filter(|host| {
                host.len() <= 255
                    && host
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "-._:[]".contains(c))
            })
            .ok_or_else(|| anyhow!(PROXY_UNREADABLE))?;
        let address = format!("{host}:{}", url.port().unwrap_or(default_port));

        let mut proxy = reqwest::Proxy::all(format!("{}://{address}", url.scheme()))
            .map_err(|_| anyhow!("The proxy {address} can't be used"))?;
        // reqwest decodes both. The ones in the address are encoded already
        let (username, password) = if !conf.username.is_empty() && !conf.password.is_empty() {
            (
                conf.username.replace('%', "%25"),
                conf.password.replace('%', "%25"),
            )
        } else {
            (
                url.username().to_owned(),
                url.password().unwrap_or_default().to_owned(),
            )
        };
        if !username.is_empty() && !password.is_empty() {
            // An address over 64 KB is one reqwest can't parse
            if username.len().max(password.len()) > 8192 {
                bail!("The proxy {address} can't be used: its user name or password is too long");
            }
            proxy = proxy.basic_auth(&username, &password);
        }
        Ok(Self {
            proxy,
            names: Arc::new(ProxyNames { host, address }),
        })
    }
}

/// The system's name lookup, which names the proxy when it is the proxy's
/// name that doesn't resolve.
struct ProxyNames {
    host: String,
    address: String,
}

impl Resolve for ProxyNames {
    fn resolve(&self, name: Name) -> Resolving {
        let proxy = (name.as_str() == self.host).then(|| self.address.clone());
        Box::pin(async move {
            match (tokio::net::lookup_host((name.as_str(), 0)).await, proxy) {
                (Ok(addrs), _) => Ok(Box::new(addrs.collect::<Vec<_>>().into_iter()) as Addrs),
                (Err(e), Some(proxy)) => {
                    Err(format!("The proxy {proxy} can't be used: {e}").into())
                }
                (Err(e), None) => Err(e.into()),
            }
        })
    }
}

/// Resolves nothing and gives the reason.
struct NoNames(String);

impl Resolve for NoNames {
    fn resolve(&self, _: Name) -> Resolving {
        let reason = self.0.clone();
        Box::pin(async move { Err(reason.into()) })
    }
}

/// A client whose every request fails with `$reason`: it sends all of them to
/// a proxy whose name never resolves.
macro_rules! refusing_client {
    ($Client: ty, $reason: expr) => {{
        install_crypto_provider();
        <$Client>::builder()
            .no_proxy()
            .use_rustls_tls()
            .tls_built_in_root_certs(false)
            .proxy(reqwest::Proxy::all("http://proxy.invalid").expect("a valid address"))
            .dns_resolver(Arc::new(NoNames($reason)))
            .build()
            .expect("a client that loads no certificates")
    }};
}

/// With a proxy configured the client never connects without it: when the
/// proxy can't be set up, every request of the client fails and says why.
macro_rules! configure_http_client {
    ($builder:expr, $tls_type:expr, $danger_accept_invalid_cert:expr, $Client: ty) => {{
        // https://github.com/rustdesk/rustdesk/issues/11569
        // https://docs.rs/reqwest/latest/reqwest/struct.ClientBuilder.html#method.no_proxy
        let mut builder = $builder.no_proxy();

        match $tls_type {
            TlsType::Plain => {}
            TlsType::NativeTls => {
                builder = builder.use_native_tls();
                if $danger_accept_invalid_cert {
                    builder = builder.danger_accept_invalid_certs(true);
                }
            }
            TlsType::Rustls => {
                #[cfg(any(target_os = "android", target_os = "ios"))]
                match hbb_common::verifier::client_config($danger_accept_invalid_cert) {
                    Ok(client_config) => {
                        builder = builder.use_preconfigured_tls(client_config);
                    }
                    Err(e) => {
                        hbb_common::log::error!("Failed to get client config: {}", e);
                    }
                }
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                {
                    install_crypto_provider();
                    builder = builder.use_rustls_tls();
                    if $danger_accept_invalid_cert {
                        builder = builder.danger_accept_invalid_certs(true);
                    }
                }
            }
        }

        let client = if let Some(conf) = configured_proxy() {
            let proxied = HttpProxy::from_conf(&conf).and_then(|p| {
                let address = p.names.address.clone();
                builder
                    .proxy(p.proxy)
                    .dns_resolver(p.names)
                    .build()
                    .map_err(|e| anyhow!("The proxy {address} can't be used: {e:?}"))
            });
            proxied.unwrap_or_else(|e| {
                log::error!("{e}");
                refusing_client!($Client, e.to_string())
            })
        } else {
            builder.build().unwrap_or_else(|e| {
                info!("Failed to create a client: {}", e);
                <$Client>::new()
            })
        };

        client
    }};
}

pub fn create_http_client(tls_type: TlsType, danger_accept_invalid_cert: bool) -> SyncClient {
    let builder = SyncClient::builder();
    configure_http_client!(builder, tls_type, danger_accept_invalid_cert, SyncClient)
}

pub fn create_http_client_async(
    tls_type: TlsType,
    danger_accept_invalid_cert: bool,
) -> AsyncClient {
    let builder = AsyncClient::builder();
    configure_http_client!(builder, tls_type, danger_accept_invalid_cert, AsyncClient)
}

/// Whose TLS settings a request to `url` uses. The result goes to the log, so
/// of an https proxy only the host and port come back.
pub fn get_url_for_tls<'a>(url: &'a str, proxy_conf: &'a Option<Socks5Server>) -> &'a str {
    if is_plain(url) {
        if let Some(conf) = proxy_conf {
            if let Some(proxy) = conf.proxy.strip_prefix("https://") {
                if HttpProxy::from_conf(conf).is_ok() {
                    let proxy = proxy.rsplit_once('@').map_or(proxy, |(_, host)| host);
                    return proxy.split(['/', '\\', '?', '#']).next().unwrap_or(proxy);
                }
            }
        }
    }
    url
}

pub fn create_http_client_with_url(url: &str) -> SyncClient {
    let proxy_conf = Config::get_socks();
    let tls_url = get_url_for_tls(url, &proxy_conf);
    let tls_type = get_cached_tls_type(tls_url);
    let is_tls_type_cached = tls_type.is_some();
    let tls_type = tls_type.unwrap_or(TlsType::Rustls);
    let tls_danger_accept_invalid_cert = get_cached_tls_accept_invalid_cert(tls_url);
    create_http_client_with_url_(
        url,
        tls_url,
        tls_type,
        is_tls_type_cached,
        tls_danger_accept_invalid_cert,
        tls_danger_accept_invalid_cert,
    )
}

/// Whether a request of a pinned download may go to `next`: https, the
/// same host and port as `first`, no user part.
pub fn same_https_origin(first: &url::Url, next: &url::Url) -> bool {
    next.scheme() == "https"
        && first.scheme() == "https"
        && next.host_str().is_some()
        && next.host_str() == first.host_str()
        && next.port_or_known_default() == first.port_or_known_default()
        && next.username().is_empty()
        && next.password().is_none()
}

/// A client for a download from one https origin: no preliminary request,
/// https only, rustls with certificate checks, and a redirect followed
/// only to the same origin over https (at most 10). The proxy of the
/// configuration applies, as for every other client.
pub fn create_pinned_https_client(url: &str) -> ResultType<SyncClient> {
    let first = url::Url::parse(url)?;
    if first.scheme() != "https" || first.host_str().is_none() {
        bail!("A pinned download needs an https address");
    }
    let policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 10 {
            attempt.error("too many redirects")
        } else if same_https_origin(&first, attempt.url()) {
            attempt.follow()
        } else {
            attempt.error("a redirect away from the package's https origin")
        }
    });
    install_crypto_provider();
    let mut builder = SyncClient::builder()
        .no_proxy()
        .https_only(true)
        .redirect(policy)
        .use_rustls_tls();
    if let Some(conf) = configured_proxy() {
        let p = HttpProxy::from_conf(&conf)?;
        builder = builder.proxy(p.proxy).dns_resolver(p.names);
    }
    Ok(builder.build()?)
}

pub(crate) fn create_https_client_without_redirects() -> ResultType<AsyncClient> {
    install_crypto_provider();
    let mut builder = AsyncClient::builder()
        .no_proxy()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .use_rustls_tls();
    if let Some(conf) = configured_proxy() {
        let p = HttpProxy::from_conf(&conf)?;
        builder = builder.proxy(p.proxy).dns_resolver(p.names);
    }
    Ok(builder.build()?)
}

pub fn create_http_client_with_url_strict(url: &str) -> ResultType<SyncClient> {
    let parsed_url = url::Url::parse(url)?;
    if parsed_url.scheme() != "https" {
        bail!("Strict HTTP client requires HTTPS: {}", url);
    }
    let proxy_conf = Config::get_socks();
    let tls_url = get_url_for_tls(url, &proxy_conf);
    let cached_tls_type = get_cached_tls_type(tls_url);
    let cached_danger_accept_invalid_cert = get_cached_tls_accept_invalid_cert(tls_url);
    let can_reuse_cached_probe =
        cached_tls_type.is_some() && cached_danger_accept_invalid_cert == Some(false);
    let tls_type = if can_reuse_cached_probe {
        cached_tls_type.unwrap_or(TlsType::Rustls)
    } else {
        TlsType::Rustls
    };
    Ok(create_http_client_with_url_(
        url,
        tls_url,
        tls_type,
        can_reuse_cached_probe,
        Some(false),
        Some(false),
    ))
}

fn create_http_client_with_url_(
    url: &str,
    tls_url: &str,
    tls_type: TlsType,
    is_tls_type_cached: bool,
    danger_accept_invalid_cert: Option<bool>,
    original_danger_accept_invalid_cert: Option<bool>,
) -> SyncClient {
    let mut client = create_http_client(tls_type, danger_accept_invalid_cert.unwrap_or(false));
    if is_tls_type_cached && original_danger_accept_invalid_cert.is_some() {
        return client;
    }
    if let Err(e) = client.head(url).send() {
        if e.is_request() {
            match (tls_type, is_tls_type_cached, danger_accept_invalid_cert) {
                (TlsType::Rustls, _, None) => {
                    log::warn!(
                        "Failed to connect to server {} with rustls-tls: {:?}, trying accept invalid cert",
                        tls_url,
                        e
                    );
                    client = create_http_client_with_url_(
                        url,
                        tls_url,
                        tls_type,
                        is_tls_type_cached,
                        Some(true),
                        original_danger_accept_invalid_cert,
                    );
                }
                (TlsType::Rustls, false, Some(_)) => {
                    log::warn!(
                        "Failed to connect to server {} with rustls-tls: {:?}, trying native-tls",
                        tls_url,
                        e
                    );
                    client = create_http_client_with_url_(
                        url,
                        tls_url,
                        TlsType::NativeTls,
                        is_tls_type_cached,
                        original_danger_accept_invalid_cert,
                        original_danger_accept_invalid_cert,
                    );
                }
                (TlsType::NativeTls, _, None) => {
                    log::warn!(
                        "Failed to connect to server {} with native-tls: {:?}, trying accept invalid cert",
                        tls_url,
                        e
                    );
                    client = create_http_client_with_url_(
                        url,
                        tls_url,
                        tls_type,
                        is_tls_type_cached,
                        Some(true),
                        original_danger_accept_invalid_cert,
                    );
                }
                _ => {
                    log::error!(
                        "Failed to connect to server {} with {:?}, err: {:?}.",
                        tls_url,
                        tls_type,
                        e
                    );
                }
            }
        } else {
            log::warn!(
                "Failed to connect to server {} with {:?}, err: {}.",
                tls_url,
                tls_type,
                e
            );
        }
    } else {
        log::info!(
            "Successfully connected to server {} with {:?}",
            tls_url,
            tls_type
        );
        upsert_tls_cache(
            tls_url,
            tls_type,
            danger_accept_invalid_cert.unwrap_or(false),
        );
    }
    client
}

pub async fn create_http_client_async_with_url(url: &str) -> AsyncClient {
    let proxy_conf = Config::get_socks();
    let tls_url = get_url_for_tls(url, &proxy_conf);
    let tls_type = get_cached_tls_type(tls_url);
    let is_tls_type_cached = tls_type.is_some();
    let tls_type = tls_type.unwrap_or(TlsType::Rustls);
    let danger_accept_invalid_cert = get_cached_tls_accept_invalid_cert(tls_url);
    create_http_client_async_with_url_(
        url,
        tls_url,
        tls_type,
        is_tls_type_cached,
        danger_accept_invalid_cert,
        danger_accept_invalid_cert,
    )
    .await
}

pub async fn create_http_client_async_with_url_strict(url: &str) -> ResultType<AsyncClient> {
    let parsed_url = url::Url::parse(url)?;
    if parsed_url.scheme() != "https" {
        bail!("Strict HTTP client requires HTTPS: {}", url);
    }
    let proxy_conf = Config::get_socks();
    let tls_url = get_url_for_tls(url, &proxy_conf);
    let cached_tls_type = get_cached_tls_type(tls_url);
    let cached_danger_accept_invalid_cert = get_cached_tls_accept_invalid_cert(tls_url);
    let can_reuse_cached_probe =
        cached_tls_type.is_some() && cached_danger_accept_invalid_cert == Some(false);
    let tls_type = if can_reuse_cached_probe {
        cached_tls_type.unwrap_or(TlsType::Rustls)
    } else {
        TlsType::Rustls
    };
    Ok(create_http_client_async_with_url_(
        url,
        tls_url,
        tls_type,
        can_reuse_cached_probe,
        Some(false),
        Some(false),
    )
    .await)
}

#[async_recursion]
async fn create_http_client_async_with_url_(
    url: &str,
    tls_url: &str,
    tls_type: TlsType,
    is_tls_type_cached: bool,
    danger_accept_invalid_cert: Option<bool>,
    original_danger_accept_invalid_cert: Option<bool>,
) -> AsyncClient {
    let mut client =
        create_http_client_async(tls_type, danger_accept_invalid_cert.unwrap_or(false));
    if is_tls_type_cached && original_danger_accept_invalid_cert.is_some() {
        return client;
    }
    if let Err(e) = client.head(url).send().await {
        match (tls_type, is_tls_type_cached, danger_accept_invalid_cert) {
            (TlsType::Rustls, _, None) => {
                log::warn!(
                    "Failed to connect to server {} with rustls-tls: {:?}, trying accept invalid cert",
                    tls_url,
                    e
                );
                client = create_http_client_async_with_url_(
                    url,
                    tls_url,
                    tls_type,
                    is_tls_type_cached,
                    Some(true),
                    original_danger_accept_invalid_cert,
                )
                .await;
            }
            (TlsType::Rustls, false, Some(_)) => {
                log::warn!(
                    "Failed to connect to server {} with rustls-tls: {:?}, trying native-tls",
                    tls_url,
                    e
                );
                client = create_http_client_async_with_url_(
                    url,
                    tls_url,
                    TlsType::NativeTls,
                    is_tls_type_cached,
                    original_danger_accept_invalid_cert,
                    original_danger_accept_invalid_cert,
                )
                .await;
            }
            (TlsType::NativeTls, _, None) => {
                log::warn!(
                    "Failed to connect to server {} with native-tls: {:?}, trying accept invalid cert",
                    tls_url,
                    e
                );
                client = create_http_client_async_with_url_(
                    url,
                    tls_url,
                    tls_type,
                    is_tls_type_cached,
                    Some(true),
                    original_danger_accept_invalid_cert,
                )
                .await;
            }
            _ => {
                log::error!(
                    "Failed to connect to server {} with {:?}, err: {:?}.",
                    tls_url,
                    tls_type,
                    e
                );
            }
        }
    } else {
        log::info!(
            "Successfully connected to server {} with {:?}",
            tls_url,
            tls_type
        );
        upsert_tls_cache(
            tls_url,
            tls_type,
            danger_accept_invalid_cert.unwrap_or(false),
        );
    }
    client
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    #[test]
    fn a_pinned_download_follows_only_its_own_https_origin() {
        let first = url::Url::parse("https://packages.wazuh.com/4.x/a.deb").unwrap();
        for (next, ok) in [
            ("https://packages.wazuh.com/4.x/b.deb", true),
            ("https://packages.wazuh.com:443/4.x/b.deb", true),
            ("http://packages.wazuh.com/4.x/b.deb", false),
            ("https://mirror.example.com/4.x/b.deb", false),
            ("https://packages.wazuh.com.evil.example/b.deb", false),
            ("https://packages.wazuh.com:8443/b.deb", false),
            ("https://user@packages.wazuh.com/b.deb", false),
        ] {
            let next = url::Url::parse(next).unwrap();
            assert_eq!(same_https_origin(&first, &next), ok, "{next}");
        }
        let mirror = url::Url::parse("https://mirror.lan:8443/w.deb").unwrap();
        let same = url::Url::parse("https://mirror.lan:8443/x/w.deb").unwrap();
        assert!(same_https_origin(&mirror, &same));
        assert!(create_pinned_https_client("http://packages.wazuh.com/a.deb").is_err());
    }

    /// The client sends nothing over plain http: not the first request,
    /// and not a redirect's.
    #[test]
    fn a_pinned_client_refuses_plain_http() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let client = create_pinned_https_client("https://packages.wazuh.com/a.deb").unwrap();
        let err = client
            .get(format!("http://127.0.0.1:{port}/a.deb"))
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .unwrap_err();
        assert!(err.is_builder() || err.to_string().contains("https"), "{err}");
        // Nothing reached the listener
        let mut got = Vec::new();
        if let Ok((mut stream, _)) = listener.accept() {
            let _ = stream.read_to_end(&mut got);
            let _ = stream.write_all(b"");
        }
        assert!(got.is_empty(), "a plain http request went out");
    }

    pub(super) const OWN_PROCESS: &str = "NEODESK_TEST_OWN_PROCESS";

    /// For a test that uses a proxy: runs `test`, the caller's full name, again in a
    /// process and a home of its own and returns true when it passed. In that
    /// process it returns false and the test goes on.
    pub(crate) fn ran_in_own_process(test: &str) -> bool {
        if std::env::var_os(OWN_PROCESS).is_some() {
            return false;
        }
        let home = std::env::temp_dir().join(format!("neodesk-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&home).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([test, "--exact", "--nocapture"])
            .env(OWN_PROCESS, "1")
            .env("HOME", &home)
            .env_remove("XDG_CONFIG_HOME")
            .output();
        std::fs::remove_dir_all(&home).ok();
        let output = output.unwrap();
        let printed = String::from_utf8_lossy(&output.stdout);
        // A wrong name runs no test and succeeds
        assert!(
            output.status.success() && printed.contains("1 passed"),
            "{test} in its own process: {}\n{printed}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        true
    }

    fn set_proxy(proxy: &str, username: &str, password: &str) {
        Config::set_socks(Some(Socks5Server {
            proxy: proxy.to_owned(),
            username: username.to_owned(),
            password: password.to_owned(),
        }));
    }

    /// A proxy that can't be used stops every request, and the error names
    /// the proxy without its user name and password.
    #[test]
    fn no_request_goes_out_without_the_configured_proxy() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        if ran_in_own_process(
            "hbbs_http::http_client::tests::no_request_goes_out_without_the_configured_proxy",
        ) {
            return;
        }
        // Counts the connections and closes each one
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = server.local_addr().unwrap();
        let arrived = Arc::new(AtomicUsize::new(0));
        let counter = arrived.clone();
        std::thread::spawn(move || {
            for _stream in server.incoming() {
                counter.fetch_add(1, Ordering::SeqCst);
            }
        });
        let plain = format!("http://{address}/");
        let https = format!("https://{address}/");
        let limit = std::time::Duration::from_secs(5);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        // Without a proxy the request arrives, so the check below can fail
        Config::set_socks(None);
        let client = create_http_client(TlsType::Plain, false);
        assert!(client.get(&plain).timeout(limit).send().is_err());
        assert!(
            arrived.swap(0, Ordering::SeqCst) > 0,
            "the direct request did not arrive"
        );

        const GONE: &str = "doesnotresolve.invalid:1080";
        const UNREADABLE: &str = "can't be read";
        for (proxy, username, password, told) in [
            ("socks5://doesnotresolve.invalid:1080", "", "", GONE),
            ("doesnotresolve.invalid:1080", "anna", "hidden", GONE),
            ("http://doesnotresolve.invalid:1080", "anna", "hidden", GONE),
            ("https://doesnotresolve.invalid:1080", "", "", GONE),
            ("socks5://anna:hidden@doesnotresolve.invalid", "", "", GONE),
            ("anna:hidden@doesnotresolve.invalid:1080", "", "", GONE),
            // reqwest drops a proxy with a user name alone, or with a host
            // it can't parse
            ("http://anna@doesnotresolve.invalid:1080", "", "", GONE),
            (
                "socks5://b\u{fc}cher.invalid:1080",
                "",
                "",
                "xn--bcher-kva.invalid:1080",
            ),
            ("socks5://not\"a{host.invalid:1080", "", "", UNREADABLE),
            (
                "socks5://anna:12/hidden@doesnotresolve.invalid",
                "",
                "",
                UNREADABLE,
            ),
            ("socks5://anna:hidden", "", "", UNREADABLE),
            ("", "anna", "hidden", UNREADABLE),
            (
                "socks4://anna:hidden@doesnotresolve.invalid",
                "",
                "",
                "only http, https and socks5",
            ),
        ] {
            set_proxy(proxy, username, password);
            let check = |error: String| {
                assert_eq!(
                    arrived.load(Ordering::SeqCst),
                    0,
                    "{proxy:?}: a request went out without the proxy"
                );
                assert!(
                    !error.contains("anna") && !error.contains("hidden"),
                    "{proxy:?}: the error holds the user name or password: {error}"
                );
                assert!(error.contains(told), "{proxy:?}: {error}");
            };
            for (url, client) in [
                (&plain, Ok(create_http_client(TlsType::Plain, false))),
                (&https, Ok(create_http_client_with_url(&https))),
                (&https, create_pinned_https_client(&https)),
            ] {
                check(match client {
                    Ok(client) => format!("{:?}", client.get(url).timeout(limit).send()),
                    Err(e) => format!("{e:?}"),
                });
            }
            runtime.block_on(async {
                for (url, client) in [
                    (&plain, Ok(create_http_client_async(TlsType::Plain, false))),
                    (&https, Ok(create_http_client_async_with_url(&https).await)),
                    (&https, create_https_client_without_redirects()),
                ] {
                    check(match client {
                        Ok(client) => format!("{:?}", client.get(url).timeout(limit).send().await),
                        Err(e) => format!("{e:?}"),
                    });
                }
            });
        }
        // The address whose TLS settings count goes to the log
        for (proxy, whose) in [
            ("https://anna:hidden@proxy.example:8443", "proxy.example:8443"),
            ("https://proxy.example:8443/hidden", "proxy.example:8443"),
            ("https://anna:hidden", plain.as_str()),
            ("https://anna:12/hidden@proxy.example", plain.as_str()),
        ] {
            let conf = Some(Socks5Server {
                proxy: proxy.to_owned(),
                ..Default::default()
            });
            assert_eq!(get_url_for_tls(&plain, &conf), whose);
        }
    }

    /// Requests go to the proxy as soon as it works again, with the user name
    /// and password of the fields before the ones in the address.
    #[test]
    fn requests_go_through_the_configured_proxy() {
        use hbb_common::base64::{engine::general_purpose::STANDARD, Engine};
        use std::io::{Read, Write};
        if ran_in_own_process(
            "hbbs_http::http_client::tests::requests_go_through_the_configured_proxy",
        ) {
            return;
        }
        let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = proxy.local_addr().unwrap().port();
        let get = || {
            create_http_client(TlsType::Plain, false)
                .get("http://192.0.2.1/path")
                .timeout(std::time::Duration::from_secs(5))
                .send()
        };
        for (address, username, password, sent) in [
            ("http://localhost", "", "", None),
            (
                "http://a%40b:in%25url@localhost",
                "",
                "",
                Some("a@b:in%url"),
            ),
            ("http://a:url@localhost", "anna", "", Some("a:url")),
            (
                "http://a:url@localhost",
                "anna",
                "50%41:/@",
                Some("anna:50%41:/@"),
            ),
        ] {
            set_proxy("http://doesnotresolve.invalid:3128", "", "");
            assert!(get().is_err());
            set_proxy(&format!("{address}:{port}"), username, password);
            let request = std::thread::scope(|scope| {
                let answered = scope.spawn(|| {
                    let (mut stream, _) = proxy.accept().unwrap();
                    let mut request = Vec::new();
                    let mut buf = [0; 1024];
                    while !request.ends_with(b"\r\n\r\n") {
                        let n = stream.read(&mut buf).unwrap();
                        assert!(n > 0, "the request ended early");
                        request.extend_from_slice(&buf[..n]);
                    }
                    stream
                        .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                        .unwrap();
                    String::from_utf8(request).unwrap()
                });
                assert_eq!(get().unwrap().status(), 204);
                answered.join().unwrap()
            });
            assert!(
                request.starts_with("GET http://192.0.2.1/path "),
                "{request}"
            );
            let authorization = request
                .lines()
                .find_map(|line| line.strip_prefix("proxy-authorization: Basic "))
                .map(str::to_owned);
            assert_eq!(
                authorization,
                sent.map(|sent| STANDARD.encode(sent)),
                "{address}"
            );
        }

        // Without a scheme it is a socks5 proxy
        set_proxy(&format!("localhost:{port}"), "", "");
        std::thread::scope(|scope| {
            let greeting = scope.spawn(|| {
                let mut greeting = [0; 3];
                proxy.accept().unwrap().0.read_exact(&mut greeting).unwrap();
                greeting
            });
            assert!(get().is_err());
            assert_eq!(greeting.join().unwrap(), [5, 1, 0]);
        });
    }

    /// Both TLS stacks reach a Go server that takes nothing but
    /// X25519MLKEM768, and one that knows only X25519. native-tls is the
    /// OpenSSL built with the app; Windows and macOS bring their own.
    #[cfg(target_os = "linux")]
    #[test]
    fn requests_use_the_hybrid_key_exchange() {
        use std::io::BufRead;
        use std::process::{Command, Stdio};
        let go = std::env::var("GO").unwrap_or_else(|_| "go".to_owned());
        let mut server = Command::new(go)
            .args([
                "run",
                concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/libs/hbb_common/src/testdata/tls_server.go"
                ),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("this test needs Go 1.24 or newer, on PATH or named by GO");
        let ports: std::collections::HashMap<String, u16> =
            std::io::BufReader::new(server.stdout.take().unwrap())
                .lines()
                .map(|line| line.unwrap())
                .take_while(|line| line != "ready")
                .map(|line| {
                    let (name, port) = line.split_once(' ').unwrap();
                    (name.to_owned(), port.parse().unwrap())
                })
                .collect();
        let mut failed = Vec::new();
        for tls_type in [TlsType::Rustls, TlsType::NativeTls] {
            for name in ["hybrid", "x25519", "tls12"] {
                let url = format!("https://127.0.0.1:{}/", ports[name]);
                if let Err(e) = create_http_client(tls_type, true).get(url).send() {
                    failed.push(format!("{tls_type:?} {name}: {e:?}"));
                }
            }
        }
        // It ends when its stdin closes
        drop(server.stdin.take());
        let _ = server.wait();
        assert!(failed.is_empty(), "{failed:#?}");
    }
}
