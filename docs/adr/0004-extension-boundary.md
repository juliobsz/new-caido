# 0004. Extend project operations through narrow capabilities

**Status** — Proposed for post-v1 extensions. No runtime selection is needed for the desktop milestone.

The inventory calls for community extensions, scripts and an optional assistant. Capture contents may contain private data and untrusted instructions. Loading arbitrary native libraries into the GUI process would couple third-party code to private Rust and GPUI types and give it access to the whole project process.

Start with built-in actions. When two real extensions need the same operation, define a versioned data contract around it. First candidates are reading selected, redacted metadata, contributing an annotation and describing an inspector panel. The host renders declared UI contributions. Identify extensions by publisher, package, version and granted capabilities. Persist grants per project. An upgrade requesting new privileges requires a new decision.

Evaluate a restricted WebAssembly runtime against an isolated worker using a representative offline decoder. Compare memory limits, cancellation, startup cost and cross-platform packaging before selecting one. Bound input, output, memory and time. A failed extension must be stoppable without losing a capture session. Keep API keys in the OS credential store. User-visible disclosure and consent precede transmission of selected data to an AI provider.

Delay distribution infrastructure until local install, revocation, compatibility checks and failure isolation work. Revisit the boundary if real extensions cannot express their views through host-rendered contributions.
