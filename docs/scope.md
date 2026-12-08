# Feature coverage

[The original inventory](features.md) is preserved verbatim. The names below match it exactly. **M0–M4** lead to the first desktop release. **D1–D4** are later increments with acceptance cases in the [expansion spec](specs/expansion.md). **Inventory** retains product intent without scheduling an implementation. A partial entry names the supported subset explicitly.

| Original features | Delivery | Scope |
| --- | --- | --- |
| HTTP/HTTPS Proxy, TLS Pass-through | M2–M3 | Explicit browser proxy, HTTP/1.1 inspection and opaque HTTPS tunnels. |
| CA Certificate Manager | M3, D1 | Create and export the public certificate first. Import and rotation follow with trust-state and recovery tests. |
| Multiple Listeners, Upstream Proxy, DNS Rewrites, Client Certificates, Platform Authentication | D1 | Per-listener configuration, profile validation and platform-specific interoperability. Track HTTP and SOCKS upstreams and Basic and NTLM support individually. |
| HTTP/2 Support | D1 | Qualify inspection, then standard editing and manual sending. |
| Invisible Proxy | D1 conditional | Platform-specific capture for an explicitly selected local client depends on qualifying routing setup, privileges and cleanup. |
| Raw Sending | Inventory | Byte-exact transmission of malformed messages. |
| HTTP History, Logger | M1–M2, D1, D3 | Begin with durable proxy history. Additional built-in sources and extension events carry explicit provenance when those sources ship. |
| Intercept, WebSocket Intercept, WebSocket History, Original vs Modified | D1 | Interactive pause decisions, WebSocket evidence and immutable revision comparison. |
| Match & Replace | D1, D3 partial | Preview and apply text or regex transforms to selected drafts. Scripted offline transforms depend on extension isolation. Live automatic rewriting remains inventory. |
| Scope, Saved Filters, Colors and Notes | M4 | Persist scope labels, named field filters, colors and text notes per project. |
| Query Language | M4, D1 | Start with method, host and status, then extend to headers and body predicates. |
| Sitemap, Sitemap Comparison, Global Search, Custom Columns, Organizer | D1 | Tree and snapshot views, bounded project search and saved collections. Snapshot comparisons report observed differences. |
| Message Editor, Inspector | M1, D1 | Read-only text, metadata and hex first. Structured editing and isolated rendered views follow. |
| Replay, WebSocket Replay, cURL Import and Copy, Environment Variables | D1 | Explicit per-message manual operations, supported interchange and named environments. |
| Replay Groups, Race Condition Testing | Inventory | Grouped execution and timing-sensitive testing. |
| Fuzzer, Attack Modes, Payload Generators, Payload Processors, Result Extractors, Rate Control, File Manager | Inventory | The original request-variation toolset and its supporting features. |
| Decoder, Comparer, Content-Type Converter | D2 | Offline, bounded transformations and comparison with the source preserved. |
| Sequencer, JWT Editor, GraphQL Analyzer | D2 | Local sample statistics, token editing with explicitly selected keys, and a schema-aware GraphQL document editor. Live schema operations retain inventory status. |
| Request Minimizer | Inventory | Automatic minimization through repeated live requests. |
| Authorization Matrix | D2 partial | Compare already-captured, role-labelled observations. User-reviewed evidence determines the reported interpretation. |
| Session Switcher, Cookie Jar | D1 | Explicit identity choice, isolated jars and standards-based cookie expiry and selection. |
| Authorization Testing, Session Rules, Macros | Inventory | Cross-identity execution and automated session flows. |
| Target Analyzer, Passive Scanner, Vulnerable Library Detector | D2 | Analyze saved evidence, emit attributable findings and attach uncertainty to component identification. |
| JavaScript Analyzer, API Scanner, Custom Checks | D2 partial | Offline asset inspection, API description import and declarative passive checks. Live endpoint testing and secret discovery retain inventory status. |
| Callback Server (OAST), Crawler, Content Discovery, Parameter Discovery, Active Scanner, Recorded Login | Inventory | Original discovery, scanning and authenticated testing proposals. |
| DOM Testing, CSRF PoC Generator, Clickjacking PoC Generator | Inventory | Client-side testing and proof-of-concept generation. |
| Findings, Reports | D2 | Findings with evidence and analyst disposition. Redacted HTML, Markdown and XML output. |
| Export | M4 | Selected traffic as JSON and metadata as CSV. |
| Workflows, Scripts | D3 partial | Offline analysis and transformation of selected evidence. |
| Plugins, Plugin Store | D3 | Versioned capabilities, local packages and an isolated extension trial before distribution. |
| API, MCP Server, AI Assistant, AI Permissions | D3 partial | Selected read operations, redacted explanations and project-scoped grants. Wider action surfaces remain inventory. |
| Projects, Backup | M1, M4 | Open and recover a local project, back up a live project, and restore to a fresh path. |
| Configuration Profiles, Command Palette, Custom Shortcuts, Context Menu, Customizable Layout, Themes | D1 | Portable settings, shared command bindings, recoverable layouts and theme tokens. |
| Task Panel | D1 | Project-scoped status and cancellation for shipped background operations. |
| Server Mode, Collaboration | D4 conditional | Require an unattended or multi-user use case and separate client, identity and consistency decisions. |
