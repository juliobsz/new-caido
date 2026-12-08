# 0003. Preserve capture evidence and derive views

**Status** — Proposed baseline for M1–M3.

Search, comparison, hex inspection and an editable draft need different representations of the same exchange. Decoding everything to a string at ingress would lose binary data. Rebuilding an original message from parsed fields would also misrepresent what the collector observed.

Assign stable IDs to connections, exchanges and revisions. Keep captured body bytes immutable, with an explicit capture layer, completeness and observed length. Keep parsed HTTP metadata beside them. A view can decode content encodings or text lazily with a resource limit. Record whether a header display was reconstructed, and whether body bytes are prior to content decoding. HTTP/2 headers are a field list associated with a stream. A displayed HTTP/1-style rendering of them is a convenience.

Edits create drafts. Applying a draft records a derived revision linked to its source. Closing an untouched draft creates no history record. Reprocessing an exchange with a newer formatter changes the view only. Preserve duplicate header values where the protocol adapter supplies them, and advertise adapter fidelity explicitly.

The cost is extra storage for saved revisions and more UI states for partial captures. Initially store changed revision content directly and share immutable, unchanged body references. Consider deltas only after measuring real projects. The acceptance test switches among pretty, text and hex views of binary and partially captured bodies, then reopens the project and compares the stored bytes to the input.
