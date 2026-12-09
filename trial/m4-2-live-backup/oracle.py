"""Independent oracle for the M4.2 live backup/restore fixture.

Stdlib only (Python's own sqlite3 build, not the Rust-bundled SQLite). It
re-derives every expected body byte from seeds and checks each artifact the
Rust harness lists in its manifest, opening every file immutable/read-only.

Usage: python -I oracle.py MANIFEST.json RESULT.json
"""

import hashlib
import json
import sqlite3
import struct
import sys
from pathlib import Path

APPLICATION_ID = 0x5742504A
FORMAT_VERSION = 3
PROJECT_CA_COLUMNS = {
    "singleton", "credential_ref", "fingerprint_sha256", "certificate_der",
    "subject_cn", "serial_hex", "not_before_ms", "not_after_ms",
    "created_at_ms", "generation",
}


def stream(seed: int, length: int) -> bytes:
    """block k = SHA-256(b"m42-body\\0" || seed u64 LE || k u64 LE)."""
    out = bytearray()
    k = 0
    while len(out) < length:
        out += hashlib.sha256(b"m42-body\0" + struct.pack("<QQ", seed, k)).digest()
        k += 1
    return bytes(out[:length])


def body_bytes(con, body_id):
    """Concatenate chunks, verifying contiguity from offset 0."""
    rows = con.execute(
        "SELECT offset, end_offset, data FROM body_chunks WHERE body_id=? ORDER BY offset",
        (body_id,),
    ).fetchall()
    data = bytearray()
    for offset, end, chunk in rows:
        if offset != len(data):
            raise AssertionError(f"body {body_id}: gap/overlap at {offset}, have {len(data)}")
        if len(chunk) != end - offset:
            raise AssertionError(f"body {body_id}: chunk length mismatch at {offset}")
        data += chunk
    return bytes(data), len(rows)


def check_artifact(manifest, art):
    path = Path(art["path"])
    errors = []
    facts = {"label": art["label"], "path": str(path)}

    def expect(cond, msg):
        if not cond:
            errors.append(msg)

    uri = path.resolve().as_uri() + "?immutable=1"
    con = sqlite3.connect(uri, uri=True)
    try:
        facts["integrity_check"] = con.execute("PRAGMA integrity_check").fetchone()[0]
        expect(facts["integrity_check"] == "ok", "integrity_check failed")
        fk = con.execute("PRAGMA foreign_key_check").fetchall()
        expect(not fk, f"foreign_key_check: {fk[:3]}")
        expect(con.execute("PRAGMA application_id").fetchone()[0] == APPLICATION_ID, "application_id")
        expect(con.execute("PRAGMA user_version").fetchone()[0] == FORMAT_VERSION, "user_version")

        pid = con.execute("SELECT project_id FROM project WHERE singleton=1").fetchone()[0]
        expect(pid == manifest["project_id"], f"project_id {pid}")

        # Credential boundary: only public metadata + opaque reference.
        cols = {r[1] for r in con.execute("PRAGMA table_info(project_ca)")}
        expect(cols == PROJECT_CA_COLUMNS, f"project_ca columns {sorted(cols)}")
        ref, fp, der = con.execute(
            "SELECT credential_ref, fingerprint_sha256, certificate_der FROM project_ca"
        ).fetchone()
        expect(ref == manifest["credential_ref"], "credential_ref changed")
        expect(fp == manifest["ca_fingerprint_sha256"], "fingerprint changed")
        expect(hashlib.sha256(der).hexdigest() == fp, "certificate_der does not hash to fingerprint")
        expect(b"PRIVATE KEY" not in der, "PEM private marker in certificate_der")

        trig = con.execute(
            "SELECT count(*) FROM sqlite_schema WHERE type='trigger' AND name='trg_body_chunks_immutable'"
        ).fetchone()[0]
        expect(trig == 1, "chunk immutability trigger missing")

        # Insertion order: seq unique, monotonic with id, below next_exchange_seq.
        seqs = [s for (s,) in con.execute("SELECT seq FROM exchanges ORDER BY id")]
        expect(seqs == sorted(seqs) and len(set(seqs)) == len(seqs), "exchange seq not monotonic")
        next_seq = con.execute("SELECT next_exchange_seq FROM project_state").fetchone()[0]
        expect(not seqs or next_seq > max(seqs), "next_exchange_seq not above max(seq)")
        facts["exchanges"] = len(seqs)

        # Every body: contiguous chunks summing to committed_len.
        total_chunks = 0
        for body_id, committed in con.execute("SELECT id, committed_len FROM bodies").fetchall():
            data, nchunks = body_bytes(con, body_id)
            total_chunks += nchunks
            expect(len(data) == committed, f"body {body_id}: chunks {len(data)} != committed {committed}")
        facts["chunks"] = total_chunks

        for b in manifest["bodies"]:
            data, _ = body_bytes(con, b["id"])
            row = con.execute("SELECT completeness FROM bodies WHERE id=?", (b["id"],)).fetchone()
            expect(row and row[0] == b["completeness"], f"body {b['id']} completeness {row}")
            want = stream(b["seed"], b["len"]) if "seed" in b else bytes.fromhex(b["hex"])
            expect(data == want, f"body {b['id']} bytes differ")

        tid = art["target_body_id"]
        data, nchunks = body_bytes(con, tid)
        committed, completeness, reason = con.execute(
            "SELECT committed_len, completeness, terminal_reason FROM bodies WHERE id=?", (tid,)
        ).fetchone()
        want = stream(manifest["target_seed"], art["target_len"])
        facts.update(
            target_committed_len=committed,
            target_completeness=completeness,
            target_chunks=nchunks,
            target_prefix_sha256=hashlib.sha256(data).hexdigest(),
            oracle_prefix_sha256=hashlib.sha256(want).hexdigest(),
        )
        expect(committed == art["target_len"], f"target committed_len {committed} != {art['target_len']}")
        expect(data == want, "target prefix bytes differ from seed stream")
        expect(completeness == art["target_completeness"], f"target completeness {completeness}")
        expect(reason == art["target_terminal_reason"], f"target terminal_reason {reason}")
    except Exception as exc:  # noqa: BLE001 - report every failure as data
        errors.append(f"exception: {exc!r}")
    finally:
        con.close()
    facts["errors"] = errors
    facts["pass"] = not errors
    return facts


def main():
    manifest = json.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))
    results = [check_artifact(manifest, a) for a in manifest["artifacts"]]
    out = {
        "python": sys.version.split()[0],
        "sqlite_python": sqlite3.sqlite_version,
        "artifacts": results,
        "pass": bool(results) and all(r["pass"] for r in results),
    }
    Path(sys.argv[2]).write_text(json.dumps(out, indent=2), encoding="utf-8")
    for r in results:
        print(f"[oracle {'PASS' if r['pass'] else 'FAIL'}] {r['label']}: "
              f"len={r.get('target_committed_len')} {r.get('target_completeness')} {r['errors']}")
    sys.exit(0 if out["pass"] else 1)


if __name__ == "__main__":
    main()
