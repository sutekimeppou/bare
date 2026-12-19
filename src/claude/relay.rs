use super::{stream::Capture, transcript};
use crate::{app::Event, provider::Response};
use anyhow::{Context, Result, bail, ensure};
use eventsource_stream::Eventsource as _;
use futures_util::{StreamExt as _, stream};
use http_body_util::{BodyExt as _, Empty, StreamBody, combinators::UnsyncBoxBody};
use hyper::{
    Request,
    body::{Bytes, Frame, Incoming},
    header,
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use serde_json::Value;
use std::{
    convert::Infallible,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot},
    task::JoinSet,
};
use tokio_util::task::AbortOnDropHandle;
use uuid::Uuid;

type Reply = hyper::Response<UnsyncBoxBody<Bytes, Infallible>>;
pub struct Exchange {
    request: Request<Incoming>,
    reply: oneshot::Sender<Reply>,
}
#[derive(Default)]
struct Gate {
    permit: Option<oneshot::Sender<Exchange>>,
    denied: bool,
}

pub struct Relay {
    pub url: String,
    gate: Arc<Mutex<Gate>>,
    _server: AbortOnDropHandle<()>,
}

impl Relay {
    pub async fn bind() -> Result<Self> {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let nonce = Uuid::new_v4();
        let url = format!("http://{}/{nonce}", listener.local_addr()?);
        let gate = Arc::new(Mutex::new(Gate::default()));
        let server = tokio::spawn(serve(
            listener,
            format!("/{nonce}/v1/messages"),
            gate.clone(),
        ));
        Ok(Self {
            url,
            gate,
            _server: AbortOnDropHandle::new(server),
        })
    }

    pub fn arm(&self) -> oneshot::Receiver<Exchange> {
        let (tx, rx) = oneshot::channel();
        *crate::recover(self.gate.lock()) = Gate {
            permit: Some(tx),
            denied: false,
        };
        rx
    }

    pub fn denied(&self) -> bool {
        crate::recover(self.gate.lock()).denied
    }
}

async fn serve(listener: TcpListener, path: String, gate: Arc<Mutex<Gate>>) {
    let mut connections = JoinSet::new();
    loop {
        let accepted = tokio::select! {
            _ = connections.join_next(), if !connections.is_empty() => continue,
            accepted = listener.accept() => accepted,
        };
        let Ok((socket, _)) = accepted else { return };
        let gate = gate.clone();
        let path = path.clone();
        connections.spawn(async move {
            let service = service_fn(move |request| route(request, path.clone(), gate.clone()));
            let _ = http1::Builder::new()
                .serve_connection(TokioIo::new(socket), service)
                .await;
        });
    }
}

async fn route(
    request: Request<Incoming>,
    path: String,
    gate: Arc<Mutex<Gate>>,
) -> Result<Reply, Infallible> {
    let valid = request.method() == "POST"
        && request.uri().path() == path
        && !request.headers().contains_key(header::ORIGIN);
    if valid {
        // Consume the permit before reading the body. Retries and idle worker
        // traffic must never be able to make a second paid request.
        let permit = {
            let mut gate = crate::recover(gate.lock());
            let permit = gate.permit.take();
            gate.denied |= permit.is_none();
            permit
        };
        if let Some(permit) = permit {
            let (reply, rx) = oneshot::channel();
            if permit.send(Exchange { request, reply }).is_ok()
                && let Ok(response) = rx.await
            {
                return Ok(response);
            }
        }
    }
    Ok(hyper::Response::builder()
        .status(if valid { 409 } else { 404 })
        .body(Empty::new().boxed_unsync())
        .expect("empty response"))
}

pub async fn forward(
    exchange: Exchange,
    messages: Vec<Value>,
    systems: &mut Option<Vec<Value>>,
    model: &str,
    forwarded: &mut bool,
    first: &mut Option<Instant>,
    emit: &mut impl FnMut(Event),
) -> Result<Response> {
    let (parts, incoming) = exchange.request.into_parts();
    let mut headers = parts.headers;
    ensure!(
        !headers.contains_key("x-api-key"),
        "Claude Code attempted API key billing instead of subscription authentication"
    );
    for key in [
        "host",
        "connection",
        "content-length",
        "transfer-encoding",
        "proxy-authorization",
        "proxy-connection",
        "accept-encoding",
    ] {
        headers.remove(key);
    }
    let mut body: Value = serde_json::from_slice(&incoming.collect().await?.to_bytes())?;
    ensure!(
        body["stream"] == true,
        "Expected a streaming Claude request"
    );
    // A local claude wrapper can add --mcp-config even with strict mode.
    let tools = body["tools"]
        .as_array_mut()
        .context("Claude Code did not load Bare's MCP tools")?;
    tools.retain(|tool| {
        matches!(
            tool["name"].as_str(),
            Some("mcp__bare__python" | "mcp__bare__wait")
        )
    });
    ensure!(
        tools.len() == 2 && tools[0]["name"] != tools[1]["name"],
        "Expected only Bare's python and wait tools from Claude Code"
    );
    transcript::restore(&mut body, messages, systems)?;
    let mut url = String::from("https://api.anthropic.com/v1/messages");
    if let Some(query) = parts.uri.query() {
        url.push('?');
        url.push_str(query);
    }
    // The request future owns the upstream stream. Dropping it on Esc or
    // steering closes the connection; no detached task can finish the turn.
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .http1_only()
        .pool_max_idle_per_host(0)
        .read_timeout(Duration::from_secs(180))
        .build()?;
    *forwarded = true;
    let upstream = client
        .post(url)
        .headers(headers)
        .header(header::ACCEPT_ENCODING, "identity")
        .json(&body)
        .send()
        .await
        .inspect_err(|err| {
            if err.is_connect() {
                *forwarded = false;
            }
        })
        .context("Anthropic request failed")?;
    drop(body);
    let status = upstream.status();
    if !status.is_success() {
        let reset = upstream
            .headers()
            .get("retry-after")
            .and_then(|s| s.to_str().ok())
            .map_or_default(|s| format!(" (retry after {s}s)"));
        let limit = upstream
            .headers()
            .get("anthropic-ratelimit-unified-reset")
            .and_then(|s| s.to_str().ok())
            .map_or_default(|s| format!(" (limit resets at {s})"));
        let error = upstream.text().await?;
        let lower = error.to_lowercase();
        if ["extra usage", "usage credits", "third-party app"]
            .iter()
            .any(|s| lower.contains(s))
        {
            bail!(
                "Claude billing: Anthropic refused subscription usage ({status}){reset}{limit}. Not retrying. {error}"
            );
        }
        bail!("Anthropic {status}{reset}{limit}: {error}");
    }
    let (tx, rx) = mpsc::channel::<Bytes>(8);
    let stream = stream::unfold(rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|b| (Ok::<_, Infallible>(Frame::data(b)), rx))
    });
    let mut reply = hyper::Response::new(StreamBody::new(stream).boxed_unsync());
    *reply.headers_mut() = upstream.headers().clone();
    for name in [
        header::CONNECTION,
        header::TRANSFER_ENCODING,
        header::CONTENT_LENGTH,
    ] {
        reply.headers_mut().remove(name);
    }
    exchange
        .reply
        .send(reply)
        .map_err(|_| anyhow::anyhow!("Claude Code disconnected"))?;
    let bytes = upstream.bytes_stream().then(move |part| {
        let tx = tx.clone();
        async move {
            if let Ok(chunk) = &part {
                let _ = tx.send(chunk.clone()).await;
            }
            part
        }
    });
    let mut events = std::pin::pin!(bytes.eventsource());
    let mut capture = Capture::default();
    while let Some(event) = events.next().await {
        capture.event(&event?.data, first, emit)?;
    }
    capture.finish(model)
}
