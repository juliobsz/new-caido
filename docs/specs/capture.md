# Capture and transport

The v1 capture session belongs to an open project. A user starts one explicit loopback listener, configures their browser to use it, and sees its status in the desktop window. HTTP/1.1 is the first inspected protocol. HTTPS through CONNECT has two explicit modes, selected-host inspection and opaque forwarding.

## Ownership and lifecycle

Use Tokio for sockets and tasks, hyper for standard HTTP message handling and rustls for TLS. Compare the protocol adapter's observations with fixtures before claiming field-order, framing or byte fidelity. Keep certificate issuance behind the small interface used by the listener. Verify key storage, certificate issuance and packaging on each supported OS before choosing a platform backend. [hyper protocol support](https://hyper.rs/) · [rustls documentation](https://docs.rs/rustls/latest/rustls/)

The session moves from idle to starting to listening. Bind failure returns it to idle with a reason. Stop closes admission, gives active streams a bounded drain period, cancels remaining tasks and flushes persistence before acknowledging. A new start gets a fresh session ID. Closing or switching the project runs the same stop path. A late event from an earlier session cannot update the new one.

Each exchange moves from headers received through body streaming to one terminal outcome per direction: complete, interrupted, truncated by configured limit, or failed. Record timing and an error category, preserving a committed prefix if available. Show a tunnel as connection metadata only. An upstream failure before response headers must still leave a diagnosable request record when storage is available.

## Network and storage behavior

- Keep network IO on the async runtime and SQLite writes off that runtime. Bound queued capture bytes as well as message count. Await capacity while the writer makes progress. On a sustained storage stall or write failure, stop new admissions, cancel affected streams, and show a session error visible even if the database is unwritable.
- Treat hop-by-hop transport fields according to the negotiated protocol. Show HTTP metadata separately from body bytes. In v1 the body view represents content before content decoding, after HTTP transfer framing. Render a clear label for derived header text, partial content and unavailable wire details.
- Default HTTPS tunnels to pass-through until the user selects hosts for inspection. Authenticate the upstream endpoint against the configured roots and hostname. An invalid upstream certificate ends that inspected connection with a clear diagnostic. Record the inspected host and trust decision category without recording private key material.
- Protect the inspection CA private material with the platform credential facility or a key protected by it. Keep a project reference and fingerprint. Public certificate export is a separate operation. Document browser-specific manual trust setup and removal. Regeneration changes the fingerprint, applies to new connections and requires an explicit trust update.
- Keep capture payloads in the project. Diagnostic logs carry IDs, sizes, protocol and error categories. Error formatting, crash reports and clipboard copies have separate disclosure paths.

## Compatibility fixtures

Use owned local endpoints with generated certificates and deterministic response bodies. Cover keep-alive with two exchanges, duplicate header values, redirects, empty bodies, chunked responses, compressed bodies, binary data, client cancellation and an origin disappearing halfway through a body. Assert the client's observed outcome as well as the storage evidence.

For HTTPS, cover explicit trust, unknown CA, upstream hostname mismatch, expired upstream certificate and pass-through. Check that opaque sessions contain zero captured content. For shutdown, stop mid-transfer and rebind the same port. For resource failures, slow the writer and simulate a failed commit. Verify bounded queues, visible failure and a recoverable project after restart.

D1 extends the same contracts to multiple listeners, negotiated HTTP/2 streams and WebSocket connection/message history. Add one protocol capability per PR with positive, interruption and mixed-protocol fixtures. Preserve stream identity when responses complete out of order, and distinguish a WebSocket frame from a reassembled message. Publish a capability matrix alongside each supported adapter.
