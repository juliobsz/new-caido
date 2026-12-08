# Features

## Proxy and network

- **HTTP/HTTPS Proxy:** captures traffic between the browser and the server, decrypting HTTPS with its own certificate.
- **CA Certificate Manager:** generates, imports, exports, and regenerates the certificate used to read HTTPS.
- **Multiple Listeners:** listens on several addresses and ports at the same time.
- **Invisible Proxy:** captures traffic from clients that don't support proxy settings.
- **TLS Pass-through:** lets traffic for chosen hosts through without decrypting it.
- **Upstream Proxy:** forwards traffic through another HTTP or SOCKS proxy.
- **DNS Rewrites:** resolves a domain to an IP defined by the user.
- **Client Certificates:** uses certificates on servers that require mTLS.
- **Platform Authentication:** authenticates automatically to servers using Basic or NTLM.
- **HTTP/2 Support:** captures, edits, and sends HTTP/2 requests.
- **Raw Sending:** sends the request byte for byte as written, without normalizing it, even if malformed.

## Traffic capture and modification

- **Intercept:** pauses requests and responses to view, edit, forward, or drop them.
- **WebSocket Intercept:** pauses WebSocket messages to view, edit, forward, or drop them.
- **HTTP History:** lists all requests and responses that passed through the proxy.
- **WebSocket History:** lists all captured WebSocket connections and messages.
- **Logger:** records traffic from every tool in the app, including plugins.
- **Match & Replace:** automatically modifies requests, responses, and WebSocket messages using text, regex, or script rules.
- **Original vs Modified:** shows the original and modified versions of each message.

## Target and organization

- **Scope:** defines which hosts and URLs are in or out of the test.
- **Sitemap:** shows discovered hosts, folders, and endpoints as a tree.
- **Sitemap Comparison:** compares what two different users can access.
- **Global Search:** searches all project traffic by text or regex.
- **Query Language:** filters traffic by fields such as host, method, status, header, and body.
- **Saved Filters:** stores filters for reuse on any screen.
- **Custom Columns:** adds table columns with values extracted from traffic.
- **Colors and Notes:** marks requests with colors and comments.
- **Organizer:** stores interesting requests in collections.

## Manual testing

- **Message Editor:** displays and edits messages in raw, pretty, hex, and rendered modes.
- **Inspector:** shows parameters, headers, and cookies in editable fields, decoding values automatically.
- **Replay:** edits and resends a request as many times as needed, keeping a send history.
- **WebSocket Replay:** edits and resends WebSocket messages.
- **Replay Groups:** sends multiple requests in sequence, over a single connection or separate connections.
- **Race Condition Testing:** sends simultaneous requests using last-byte sync or single-packet attack.
- **cURL Import and Copy:** creates a request from a cURL command and copies requests as cURL.
- **Environment Variables:** stores tokens, IDs, and other values for reuse in requests.

## Fuzzing

- **Fuzzer:** sends many variations of a request, inserting payloads at the marked positions.
- **Attack Modes:** places payloads in one position at a time, the same payload in all positions, lists in parallel, or every combination.
- **Payload Generators:** creates payloads from wordlists, numbers, dates, brute force, usernames, and null payloads.
- **Payload Processors:** applies prefix, suffix, regex, substring, case changes, encoding, decoding, and hashing before sending.
- **Result Extractors:** highlights or extracts parts of fuzzer responses into columns.
- **Rate Control:** limits concurrency and the delay between requests.
- **File Manager:** stores wordlists and other files used in tests.

## Utilities

- **Decoder:** encodes, decodes, and hashes data in multiple layers (URL, HTML, Base64, hex, MD5, SHA).
- **Comparer:** shows the differences between two requests, responses, or texts.
- **Sequencer:** analyzes the randomness of session and CSRF tokens.
- **JWT Editor:** decodes, edits, and re-signs JWT tokens.
- **GraphQL Analyzer:** runs schema introspection and helps build queries and mutations.
- **Request Minimizer:** removes unnecessary headers and parameters while keeping the same response.
- **Content-Type Converter:** converts the body between JSON, XML, and form-urlencoded.

## Authorization and sessions

- **Authorization Testing:** repeats requests as other users and logged out to find IDORs and access-control flaws.
- **Authorization Matrix:** shows in a table which roles can access each request.
- **Session Switcher:** quickly switches between accounts during testing.
- **Session Rules:** detects expired sessions and refreshes cookies and tokens automatically.
- **Macros:** records a sequence of requests, such as a login, and repeats it when needed.
- **Cookie Jar:** stores and updates the cookies used by the tools.

## Discovery and scanning

- **Callback Server (OAST):** generates unique domains and records DNS, HTTP, and SMTP interactions to detect blind vulnerabilities.
- **Crawler:** browses the application automatically to discover pages and endpoints.
- **Content Discovery:** finds hidden folders and files using wordlists.
- **Parameter Discovery:** finds hidden parameters and headers.
- **JavaScript Analyzer:** extracts endpoints, URLs, and secrets from JS files.
- **Vulnerable Library Detector:** identifies JS libraries with known vulnerabilities.
- **Target Analyzer:** summarizes the application's URLs, parameters, and attack surface.
- **Passive Scanner:** looks for issues in captured traffic without sending requests.
- **Active Scanner:** sends payloads to detect vulnerabilities in in-scope targets.
- **API Scanner:** imports OpenAPI, WSDL, or Postman files and tests the endpoints.
- **Recorded Login:** records a login so the scanner and crawler can test authenticated areas.
- **Custom Checks:** lets users create their own detection rules for the scanner.

## Client-side and proofs of concept

- **DOM Testing:** detects DOM XSS, prototype pollution, DOM clobbering, and web message flaws in the browser.
- **CSRF PoC Generator:** creates proof-of-concept HTML from a request.
- **Clickjacking PoC Generator:** creates a proof-of-concept page with an overlaid iframe.

## Results

- **Findings:** lists discovered issues with severity, evidence, and notes.
- **Reports:** generates findings reports in HTML, Markdown, or XML.
- **Export:** exports requests and responses as JSON or CSV.

## Automation, extensions, and AI

- **Workflows:** visual node editor for automating tasks, run automatically or manually.
- **Scripts:** runs small scripts to filter, transform, and analyze traffic.
- **Plugins:** lets users install and create extensions with access to the backend and the interface.
- **Plugin Store:** lists, installs, and updates community plugins.
- **API:** lets external programs control the app.
- **MCP Server:** lets AI agents use the app's tools.
- **AI Assistant:** explains requests, suggests tests, and edits payloads using the user's own API key.
- **AI Permissions:** defines which actions the AI runs on its own and which need approval.

## Application

- **Projects:** saves traffic, scope, findings, and settings separately for each target.
- **Backup:** creates and restores copies of projects.
- **Configuration Profiles:** exports, imports, and reuses settings across projects.
- **Server Mode:** runs headless on a VPS or in Docker, with authenticated access through the browser.
- **Collaboration:** shares requests, findings, and projects with the team in real time.
- **Task Panel:** shows the progress of scans, fuzzing, and crawls, with options to pause or cancel.
- **Command Palette:** opens any screen or action from the keyboard.
- **Custom Shortcuts:** lets users change keyboard shortcuts.
- **Context Menu:** sends a request to any tool with a right-click.
- **Customizable Layout:** lets users rearrange tabs, panels, and columns.
- **Themes:** switches between light, dark, and custom themes.
