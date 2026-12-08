# Desktop workbench

The primary screen has a project selector, listener state, filter field, history table and request/response inspector. A developer can open a project, start capture, find an exchange and inspect its bytes using the keyboard. Preserve the selected exchange ID when new traffic arrives or a filter reorders rows.

## Interaction contracts

| Surface | Required behavior |
| --- | --- |
| History | Virtualize rows and page summaries from the core. Append in batches. Show new arrivals without moving a user who has scrolled away. If a filter hides the selection, explain the empty detail view. |
| Detail | Load headers first, then the visible body window. Cancel stale reads when selection changes. Discard results tagged with a previous project, exchange or revision. |
| Text and hex | Hex uses byte offsets. Text is a decoded view with an explicit encoding and visible decode errors. Support byte-range copying from hex, including invalid UTF-8 and NUL. Virtualize long lines and cap decoded previews. Preserve the source on decode failure. |
| Search | Debounce field-filter edits. Show parse errors in place. In-message search reports the range and view it searched. Mark a hit in decoded text without implying identical byte offsets in an encoded representation. |
| Original and edited | Later editable views keep drafts separate from saved evidence. Cancel discards a draft. A comparison names both revisions, direction and completeness. |
| Rendering | Pretty views operate on bounded copies. Rendered HTML, when added, uses an isolated display surface with scripts, external fetches, navigation and host integration disabled. Fall back to source when isolation is unavailable. |
| Keyboard and accessibility | Give the list, filter and detail named focus targets. Keep focus visible and restoration predictable after a menu or dialog closes. Expose meaningful roles, selected row, headers and text alternatives for status colors. |
| Empty and failed states | Distinguish no capture, no matches, missing response, pending data, truncated content and failed reads. Keep the latest session failure visible after the listener stops. |

## M0 qualification

Use a deterministic release-build fixture of 100,000 summaries, including a 16 MiB binary body and a 4 MiB single-line text body. Append 100 summaries per second while scrolling, selecting, filtering and switching views. Run for ten minutes. The fixture is synthetic and can be regenerated outside the measured interval.

Proposed targets on a recorded reference machine per OS are p95 selection-to-first-visible-detail under 150 ms for locally stored bodies, p95 scroll frame time under 33 ms, and indexed first-page filter results under 250 ms after submission. Record cold open separately from warm interactions. Use event timestamps and frame instrumentation. Log queued bytes and process memory at fixed intervals, including after the window returns to idle. Verify that repeated selection does not retain every opened body and the history table never loads all 100,000 summaries at once.

Also exercise clipboard fidelity, HiDPI scaling, resize, keyboard-only navigation and the platform screen reader through the history-to-detail path. Record GPU/backend, OS, architecture, display scale, machine specs, build revision and timing sample counts. A platform-specific failure should produce an explicit fix, support-matrix adjustment or renderer decision before shipping. Carry the same fixture forward for release regression checks. These targets are proposals pending measurements.
