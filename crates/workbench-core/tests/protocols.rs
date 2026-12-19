//! Wire-level tests using local TLS origins and a real project.
mod engine_support;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use bytes::Bytes;
use engine_support::*;
use http_body_util::{BodyExt, Full};
use hyper_util::rt::{TokioExecutor, TokioIo};
use sha1::{Digest, Sha1};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::thread;
use workbench_core::engine::{DnsOverride, HookFuture, TlsOptions};
use workbench_core::net::{
    OutboundRequest, ParsedRequest, RequestSender, RequestSource, SendOptions, Target,
};
use workbench_core::websocket::{Direction, Opcode, WsInterceptQueue, WsMessage};
use workbench_core::{CaptureConfig, HookAction, HookContext, ProxyHooks, ProxySettings};

fn start(env: &mut Env, pki: &Pki) -> SocketAddr {
    env.core
        .engine()
        .unwrap()
        .apply_settings(ProxySettings {
            dns_overrides: vec![DnsOverride {
                host: "socket.example".into(),
                address: "127.0.0.1".parse().unwrap(),
            }],
            tls: TlsOptions {
                trust_native_roots: false,
                extra_roots_pem: vec![pki.pem()],
                ..Default::default()
            },
            ..Default::default()
        })
        .unwrap();
    env.core
        .start_capture(CaptureConfig::loopback(0))
        .unwrap()
        .bind_addr
}

fn server_config(pki: &Pki, h2: bool) -> Arc<rustls::ServerConfig> {
    let (chain, key) = pki.leaf(&["socket.example"]);
    let mut tls = rustls::ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .unwrap();
    tls.alpn_protocols = if h2 {
        vec![b"h2".to_vec()]
    } else {
        vec![b"http/1.1".to_vec()]
    };
    Arc::new(tls)
}

struct Edit;
impl ProxyHooks for Edit {
    fn name(&self) -> &str {
        "h2 test"
    }
    fn on_request<'a>(&'a self, _: &'a HookContext, req: &'a mut ParsedRequest) -> HookFuture<'a> {
        Box::pin(async move {
            assert_eq!(req.version, "HTTP/2");
            req.body.extend(b"!");
            HookAction::Continue
        })
    }
}

#[test]
fn h2_concurrent_streams_hooks_fallback_and_outbound() {
    let mut env = Env::new("h2");
    let pki = Pki::new("h2 test");
    let proxy = start(&mut env, &pki);
    let engine = env.core.engine().unwrap();
    engine.register_hook(Arc::new(Edit));
    let runtime = tokio::runtime::Runtime::new().unwrap();
    for h2 in [true, false] {
        let tls = server_config(&pki, h2);
        runtime.block_on(async {
            tokio::time::timeout(IO_TIMEOUT, async {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = listener.local_addr().unwrap().port();
                let origin = tokio::spawn(async move {
                    let acceptor = tokio_rustls::TlsAcceptor::from(tls);
                    loop {
                        let (tcp, _) = listener.accept().await.unwrap();
                        let io = acceptor.accept(tcp).await.unwrap();
                        tokio::spawn(async move {
                            let service = hyper::service::service_fn(
                                move |req: hyper::Request<hyper::body::Incoming>| async move {
                                    assert_eq!(
                                        req.version(),
                                        if h2 {
                                            http::Version::HTTP_2
                                        } else {
                                            http::Version::HTTP_11
                                        }
                                    );
                                    let body = req.into_body().collect().await.unwrap().to_bytes();
                                    Ok::<_, std::convert::Infallible>(http::Response::new(
                                        Full::new(body),
                                    ))
                                },
                            );
                            let _ =
                                hyper_util::server::conn::auto::Builder::new(TokioExecutor::new())
                                    .serve_connection(TokioIo::new(io), service)
                                    .await;
                        });
                    }
                });
                let authority = format!("socket.example:{port}");
                let tcp = connect_tunnel(proxy, &authority);
                tcp.set_nonblocking(true).unwrap();
                let tcp = tokio::net::TcpStream::from_std(tcp).unwrap();
                let mut roots = rustls::RootCertStore::empty();
                roots.add(env.project_ca.clone()).unwrap();
                let mut config = rustls::ClientConfig::builder_with_provider(provider())
                    .with_safe_default_protocol_versions()
                    .unwrap()
                    .with_root_certificates(roots)
                    .with_no_client_auth();
                config.alpn_protocols = vec![b"h2".to_vec()];
                let stream = tokio_rustls::TlsConnector::from(Arc::new(config))
                    .connect("socket.example".try_into().unwrap(), tcp)
                    .await
                    .unwrap();
                assert_eq!(stream.get_ref().1.alpn_protocol(), Some(&b"h2"[..]));
                let (client, conn) = hyper::client::conn::http2::handshake(
                    TokioExecutor::new(),
                    TokioIo::new(stream),
                )
                .await
                .unwrap();
                let driver = tokio::spawn(conn);
                let post = |value: &'static str| {
                    let mut client = client.clone();
                    let req = http::Request::post(format!("https://{authority}/{value}"))
                        .version(http::Version::HTTP_2)
                        .body(Full::new(Bytes::from(value)))
                        .unwrap();
                    async move {
                        let resp = client.send_request(req).await.unwrap();
                        assert_eq!(resp.status(), 200);
                        assert_eq!(
                            resp.into_body().collect().await.unwrap().to_bytes(),
                            format!("{value}!")
                        );
                    }
                };
                tokio::join!(post("alpha"), post("beta"));
                let rows: Vec<_> = env
                    .rows()
                    .into_iter()
                    .filter(|r| r.authority == authority && r.method == "POST")
                    .collect();
                assert_eq!(rows.len(), 2);
                assert_eq!(rows[0].connection_id, rows[1].connection_id);
                let mut ids = rows
                    .iter()
                    .map(|r| r.stream_id.unwrap())
                    .collect::<Vec<_>>();
                ids.sort();
                assert_eq!(ids, [1, 2]);
                for row in rows {
                    let detail = env.core.read_exchange(row.id).unwrap();
                    assert_eq!(detail.request.protocol_version, "HTTP/2");
                    assert_eq!(
                        env.body(detail.request.body.unwrap().id),
                        &row.path.as_bytes()[1..]
                    );
                    let resp = detail.response.unwrap();
                    assert_eq!(
                        resp.protocol_version,
                        if h2 { "HTTP/2" } else { "HTTP/1.1" }
                    );
                    assert_eq!(
                        env.body(resp.body.unwrap().id),
                        format!("{}!", &row.path[1..]).as_bytes()
                    );
                }
                driver.abort();
                if h2 {
                    let response = engine
                        .send(OutboundRequest {
                            target: Target::new("socket.example", port, true),
                            source: RequestSource::Replay,
                            options: SendOptions {
                                http2: true,
                                ..Default::default()
                            },
                            raw: b"POST /test HTTP/1.1\r\n\r\nmessage".to_vec(),
                        })
                        .await
                        .unwrap();
                    assert_eq!(response.parsed().unwrap().body, b"message");
                    assert!(response.raw.starts_with(b"HTTP/2 200"));
                }
                origin.abort();
            })
            .await
            .unwrap()
        });
    }
}

fn read_frame(io: &mut impl Read, masked: bool) -> (u8, Vec<u8>) {
    let mut head = [0; 2];
    io.read_exact(&mut head).unwrap();
    assert_eq!(head[1] & 128 != 0, masked);
    assert!(head[0] & 128 != 0 && head[1] & 127 < 126);
    let mut key = [0; 4];
    if masked {
        io.read_exact(&mut key).unwrap();
    }
    let mut bytes = vec![0; (head[1] & 127) as usize];
    io.read_exact(&mut bytes).unwrap();
    for (i, b) in bytes.iter_mut().enumerate() {
        *b ^= key[i % 4];
    }
    (head[0] & 15, bytes)
}

fn send(io: &mut impl Write, first: u8, data: &[u8]) {
    let key = [1, 2, 3, 4];
    io.write_all(&[first, 128 | data.len() as u8]).unwrap();
    io.write_all(&key).unwrap();
    io.write_all(
        &data
            .iter()
            .enumerate()
            .map(|(i, b)| b ^ key[i % 4])
            .collect::<Vec<_>>(),
    )
    .unwrap();
    io.flush().unwrap();
}

fn echo(mut io: impl Read + Write) {
    let head = read_head(&mut io).unwrap();
    assert!(header(&head, "sec-websocket-extensions").is_none());
    let key = header(&head, "sec-websocket-key").unwrap();
    let accept = STANDARD.encode(Sha1::digest(format!(
        "{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
    )));
    write!(io,"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n").unwrap();
    io.flush().unwrap();
    loop {
        let (op, bytes) = read_frame(&mut io, true);
        let reply = if op == 9 { 10 } else { op };
        io.write_all(&[128 | reply, bytes.len() as u8]).unwrap();
        io.write_all(&bytes).unwrap();
        io.flush().unwrap();
        if op == 8 {
            return;
        }
    }
}

fn origin(pki: &Pki, tls: bool, n: usize) -> String {
    let config = server_config(pki, false);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in listener.incoming().take(n) {
            let tcp = stream.unwrap();
            tcp.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
            if tls {
                echo(rustls::StreamOwned::new(
                    rustls::ServerConnection::new(config.clone()).unwrap(),
                    tcp,
                ));
            } else {
                echo(tcp);
            }
        }
    });
    format!("socket.example:{port}")
}

trait Socket: Read + Write {}
impl<T: Read + Write> Socket for T {}
fn upgrade(env: &Env, proxy: SocketAddr, host: &str, tls: bool) -> Box<dyn Socket> {
    let mut io: Box<dyn Socket> = if tls {
        Box::new(
            tls_client(
                connect_tunnel(proxy, host),
                &env.project_ca,
                "socket.example",
            )
            .unwrap(),
        )
    } else {
        Box::new(connect(proxy))
    };
    let prefix = if tls {
        String::new()
    } else {
        format!("ws://{host}")
    };
    write!(io,"GET {prefix}/echo HTTP/1.1\r\nHost: {host}\r\nUpgrade: WebSocket\r\nConnection: keep-alive, Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Extensions: permessage-deflate\r\n\r\n").unwrap();
    io.flush().unwrap();
    let head = read_head(&mut io).unwrap();
    assert!(head.starts_with("HTTP/1.1 101"), "{head}");
    assert!(header(&head, "upgrade").is_some());
    io
}

#[test]
fn websocket_capture_replay_and_reopen() {
    let mut env = Env::new("websocket");
    let pki = Pki::new("ws test");
    let proxy = start(&mut env, &pki);
    let engine = env.core.engine().unwrap();
    let mut events = engine.subscribe();
    for tls in [false, true] {
        let host = origin(&pki, tls, 2);
        let mut io = upgrade(&env, proxy, &host, tls);
        send(&mut io, 0x81, b"hello");
        assert_eq!(read_frame(&mut io, false), (1, b"hello".to_vec()));
        send(&mut io, 0x82, &[0, 255]);
        assert_eq!(read_frame(&mut io, false), (2, vec![0, 255]));
        send(&mut io, 1, b"frag");
        send(&mut io, 0x89, b"ping");
        assert_eq!(read_frame(&mut io, false), (10, b"ping".to_vec()));
        send(&mut io, 0x80, b"ment");
        assert_eq!(read_frame(&mut io, false), (1, b"fragment".to_vec()));
        send(&mut io, 0x88, &1000u16.to_be_bytes());
        assert_eq!(read_frame(&mut io, false).0, 8);
        drop(io);
        let reader = engine.open_reader().unwrap();
        let conn = reader.websocket_connections(None, 1).unwrap().remove(0);
        assert_eq!(conn.message_count, 10);
        assert_eq!(conn.source, "proxy");
        assert_eq!(conn.context.tls, tls);
        let id = conn.context.exchange_id;
        let messages = reader.websocket_messages(id, None, 20).unwrap();
        assert_eq!(
            messages
                .iter()
                .map(|m| m.message.opcode as u8)
                .collect::<Vec<_>>(),
            [1, 1, 2, 2, 9, 10, 1, 1, 8, 8]
        );
        assert_eq!(messages[6].message.payload, b"fragment");
        assert_eq!(messages[9].message.close_code(), Some(1000));
        assert_eq!(messages[0].direction, Direction::ToServer);
        assert_eq!(messages[1].direction, Direction::ToClient);
        assert_eq!(
            reader
                .websocket_messages(id, Some(messages[1].id), 1)
                .unwrap()[0]
                .message
                .payload,
            [0, 255]
        );
        let request = reader.websocket_request(&conn.context).unwrap();
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            tokio::time::timeout(IO_TIMEOUT, async {
                let mut replay = engine.replay_websocket(request).await.unwrap();
                for msg in [WsMessage::text("replayed"), WsMessage::binary([1, 0, 254])] {
                    replay.sender.send(msg.clone()).await.unwrap();
                    assert_eq!(replay.recv().await.unwrap(), msg);
                }
                replay.sender.close().await.unwrap();
                assert_eq!(replay.recv().await.unwrap().opcode, Opcode::Close);
            })
            .await
            .unwrap()
        });
        let saved = reader.websocket_connections(None, 1).unwrap().remove(0);
        assert_eq!(saved.source, "replay");
        assert_eq!(saved.message_count, 6);
        assert_eq!(
            reader
                .read_exchange_origin(saved.context.exchange_id)
                .unwrap()
                .origin_exchange_id,
            Some(id)
        );
    }
    let mut count = 0;
    while let Some(ev) = events.try_recv() {
        if matches!(
            ev,
            workbench_core::EngineEventRecv::Event(
                workbench_core::EngineEvent::WebSocketMessage { .. }
            )
        ) {
            count += 1;
        }
    }
    assert_eq!(count, 32);
    let path = env.path();
    env.core.close_project().unwrap();
    env.core.open_project(path).unwrap();
    let reader = env.core.open_reader().unwrap();
    let rows = reader.websocket_connections(None, 10).unwrap();
    assert_eq!(rows.len(), 4);
    assert!(rows.iter().all(|c| c.closed_ms.is_some()));
    assert_eq!(
        reader
            .websocket_messages(rows[0].context.exchange_id, None, 10)
            .unwrap()
            .len(),
        6
    );
}

#[test]
fn intercept_decisions_are_consumed_once() {
    let mut env = Env::new("ws-intercept");
    let pki = Pki::new("ws test");
    let proxy = start(&mut env, &pki);
    let engine = env.core.engine().unwrap();
    let queue = Arc::new(WsInterceptQueue::default());
    let hook = engine.register_websocket_hook(queue.clone());
    queue.set_enabled(true);
    let mut io = upgrade(&env, proxy, &origin(&pki, false, 1), false);
    let pending = || {
        assert!(wait_until(|| !queue.pending().is_empty()));
        queue.pending()[0].id
    };
    send(&mut io, 0x81, b"discard");
    let id = pending();
    assert!(queue.drop_message(id));
    assert!(!queue.forward(id));
    send(&mut io, 0x81, b"before");
    let id = pending();
    assert!(queue.edit(id, WsMessage::text("after")));
    assert!(!queue.drop_message(id));
    let id = pending();
    assert!(queue.forward(id));
    assert_eq!(read_frame(&mut io, false).1, b"after");
    queue.set_enabled(false);
    assert!(engine.unregister_websocket_hook(hook));
    send(&mut io, 0x88, &[]);
    assert_eq!(read_frame(&mut io, false).0, 8);
    let reader = engine.open_reader().unwrap();
    let conn = reader.websocket_connections(None, 1).unwrap().remove(0);
    let rows = reader
        .websocket_messages(conn.context.exchange_id, None, 10)
        .unwrap();
    assert!(rows[0].dropped);
    assert!(rows[1].edited());
    assert_eq!(rows[1].original.as_ref().unwrap().payload, b"before");
    assert_eq!(rows[1].message.payload, b"after");
}
