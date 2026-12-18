//! Per-operation outbound policy for the official downloader and untrusted artwork URLs.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use http_body_util::{BodyExt, Full, combinators::UnsyncBoxBody};
use hyper::{
    Method, Request, Response, StatusCode, Uri,
    body::{Bytes, Incoming},
    header::{self, HeaderMap, HeaderName, HeaderValue},
    service::service_fn,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use musicdl_core::{
    error::{Error, Result},
    safety::{public_ip, validate_url},
};
use std::{convert::Infallible, net::Ipv4Addr, sync::Arc, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream, lookup_host},
    sync::{OwnedSemaphorePermit, Semaphore},
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;

type Body = UnsyncBoxBody<Bytes, hyper::Error>;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

pub(crate) struct PublicProxy {
    url: String,
    cancel: CancellationToken,
}

impl PublicProxy {
    pub async fn start(operation: &CancellationToken) -> Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|_| {
                Error::new(
                    "NETWORK_POLICY",
                    "Could not start the public network guard.",
                )
            })?;
        let password = Uuid::new_v4().simple().to_string();
        let url = format!("http://musicdl:{password}@{}", listener.local_addr()?);
        let encoded = STANDARD.encode(format!("musicdl:{password}"));
        let mut authorization =
            HeaderValue::from_str(&format!("Basic {encoded}")).map_err(|_| {
                Error::new(
                    "NETWORK_POLICY",
                    "Could not authorize the public network guard.",
                )
            })?;
        authorization.set_sensitive(true);
        let cancel = operation.child_token();
        tokio::spawn(serve(listener, authorization, cancel.clone()));
        Ok(Self { url, cancel })
    }

    pub fn url(&self) -> &str {
        &self.url
    }
}

impl Drop for PublicProxy {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

async fn serve(listener: TcpListener, authorization: HeaderValue, cancel: CancellationToken) {
    let slots = Arc::new(Semaphore::new(32));
    loop {
        let stream = tokio::select! {
            _ = cancel.cancelled() => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => stream,
                Err(_) => break,
            },
        };
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            continue;
        };
        let slot = Arc::new(slot);
        let cancel = cancel.clone();
        let authorization = authorization.clone();
        tokio::spawn(async move {
            let service = service_fn(|request: Request<Incoming>| {
                let cancel = cancel.clone();
                let slot = slot.clone();
                let allowed =
                    request.headers().get(header::PROXY_AUTHORIZATION) == Some(&authorization);
                async move {
                    if !allowed {
                        let mut response =
                            empty_response(StatusCode::PROXY_AUTHENTICATION_REQUIRED);
                        response.headers_mut().insert(
                            header::PROXY_AUTHENTICATE,
                            HeaderValue::from_static("Basic realm=\"MusicDL\""),
                        );
                        return Ok(response);
                    }
                    Ok::<_, Infallible>(
                        forward(request, cancel, slot)
                            .await
                            .unwrap_or_else(empty_response),
                    )
                }
            });
            let mut builder = hyper::server::conn::http1::Builder::new();
            builder
                .timer(TokioTimer::new())
                .header_read_timeout(Duration::from_secs(10))
                .max_buf_size(64 * 1024);
            tokio::select! {
                _ = cancel.cancelled() => {},
                _ = builder.serve_connection(TokioIo::new(stream), service).with_upgrades() => {},
            }
        });
    }
}

fn empty_response(status: StatusCode) -> Response<Body> {
    let mut response = Response::new(
        Full::new(Bytes::new())
            .map_err(|never| match never {})
            .boxed_unsync(),
    );
    *response.status_mut() = status;
    response
}

fn request_target(method: &Method, uri: &Uri) -> std::result::Result<Url, StatusCode> {
    let input = if method == Method::CONNECT {
        let authority = uri.authority().ok_or(StatusCode::BAD_REQUEST)?;
        if uri.scheme().is_some()
            || uri.path_and_query().is_some()
            || authority.port_u16().is_none()
        {
            return Err(StatusCode::BAD_REQUEST);
        }
        format!("https://{authority}/")
    } else if uri.scheme_str() == Some("http") {
        uri.to_string()
    } else {
        return Err(StatusCode::BAD_REQUEST);
    };
    validate_url(&input, false).map_err(|_| StatusCode::FORBIDDEN)
}

async fn connect(url: &Url) -> std::result::Result<TcpStream, StatusCode> {
    let host = url
        .host_str()
        .ok_or(StatusCode::BAD_REQUEST)?
        .trim_matches(['[', ']']);
    let port = url.port_or_known_default().ok_or(StatusCode::BAD_REQUEST)?;
    timeout(CONNECT_TIMEOUT, async {
        let addresses = lookup_host((host, port))
            .await
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        let mut permitted = false;
        for address in addresses.filter(|address| public_ip(address.ip())) {
            permitted = true;
            // Connect to this address. A second hostname lookup would discard the policy check.
            if let Ok(Ok(stream)) =
                timeout(Duration::from_secs(4), TcpStream::connect(address)).await
            {
                return Ok(stream);
            }
        }
        Err(if permitted {
            StatusCode::BAD_GATEWAY
        } else {
            StatusCode::FORBIDDEN
        })
    })
    .await
    .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?
}

fn remove_hop_headers(headers: &mut HeaderMap) {
    let nominated = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| name.trim().parse::<HeaderName>().ok())
        .collect::<Vec<_>>();
    for name in nominated {
        headers.remove(name);
    }
    for name in [
        "connection",
        "keep-alive",
        "proxy-connection",
        "proxy-authorization",
        "proxy-authenticate",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ] {
        headers.remove(name);
    }
}

async fn forward(
    mut request: Request<Incoming>,
    cancel: CancellationToken,
    slot: Arc<OwnedSemaphorePermit>,
) -> std::result::Result<Response<Body>, StatusCode> {
    let target = request_target(request.method(), request.uri())?;
    let stream = connect(&target).await?;
    if request.method() == Method::CONNECT {
        let upgraded = hyper::upgrade::on(&mut request);
        tokio::spawn(async move {
            let _slot = slot;
            tokio::select! {
                _ = cancel.cancelled() => {},
                _ = async {
                    if let Ok(upgraded) = upgraded.await {
                        let _ = tokio::io::copy_bidirectional(&mut TokioIo::new(upgraded), &mut {stream}).await;
                    }
                } => {},
            }
        });
        return Ok(empty_response(StatusCode::OK));
    }

    let authority = request
        .uri()
        .authority()
        .ok_or(StatusCode::BAD_REQUEST)?
        .as_str();
    let host = HeaderValue::from_str(authority).map_err(|_| StatusCode::BAD_REQUEST)?;
    let path = request
        .uri()
        .path_and_query()
        .map_or("/", |path| path.as_str());
    *request.uri_mut() = path.parse().map_err(|_| StatusCode::BAD_REQUEST)?;
    remove_hop_headers(request.headers_mut());
    request.headers_mut().insert(header::HOST, host);
    request
        .headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("close"));
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    tokio::spawn(async move {
        let _slot = slot;
        tokio::select! { _ = cancel.cancelled() => {}, _ = connection => {}, }
    });
    let mut response = sender
        .send_request(request)
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    remove_hop_headers(response.headers_mut());
    Ok(response.map(BodyExt::boxed_unsync))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_accepts_absolute_http_and_https_tunnel_targets() {
        let plain = "http://media.example.org:8080/audio?q=1".parse().unwrap();
        let target = request_target(&Method::GET, &plain).unwrap();
        assert_eq!(target.port(), Some(8080));
        assert_eq!(target.query(), Some("q=1"));
        let tunnel = "media.example.org:443".parse().unwrap();
        let target = request_target(&Method::CONNECT, &tunnel).unwrap();
        assert_eq!(target.scheme(), "https");
        assert_eq!(target.host_str(), Some("media.example.org"));
        assert_eq!(
            request_target(&Method::GET, &"/audio".parse().unwrap()),
            Err(StatusCode::BAD_REQUEST)
        );
        assert_eq!(
            request_target(&Method::CONNECT, &"localhost:443".parse().unwrap()),
            Err(StatusCode::FORBIDDEN)
        );
    }
}
