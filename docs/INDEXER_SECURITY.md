# Indexer Snapshot Integrity, Authenticity & Untrusted Local-File Model

This document records the threat model and design decision for persisted Kanso file-index snapshots (`%LOCALAPPDATA%\Kanso\file_index.bin`, format `KIDX` v2).

---

## 1. Threat Model

Kanso stores its local file index cache strictly in user-writable storage (`%LOCALAPPDATA%\Kanso\file_index.bin`) with **zero Windows Registry writes**.

We consider three classes of snapshot faults:
1. **Accidental corruption or crash truncation** — power loss, disk bit-rot, antivirus interference, or interrupted writes during save.
2. **Version / schema drift** — older `KIDX` v1 files or future format versions encountered across upgrades/rollbacks.
3. **Hostile or tampered local files** — a malicious or buggy local process modifies `file_index.bin` (including recomputing a valid `blake3` digest over crafted header counts, cyclic parent links, out-of-bounds slab offsets, invalid UTF-8, or oversized allocations).

---

## 2. Authenticity vs. Integrity Decision

- **Integrity (Implemented):** `KIDX` v2 protects both the 64-byte metadata header prefix and the full payload with an unkeyed **256-bit `blake3` digest** (header bytes `64..96`). This detects accidental corruption, truncation, and bit-flips in microseconds.
- **Authenticity (Deliberately Not Keyed):** An unkeyed digest does **not** prove authenticity against a local attacker running in the same Windows user session, because any process running as the same user already has direct filesystem access to the user's files and can read/modify `%LOCALAPPDATA%\Kanso\` or any key stored alongside the binary. Introducing a DPAPI/keychain-backed MAC would add privilege/OS-state coupling without meaningfully improving security within a single-user threat boundary.
- **Zero-Trust Hydration Rule:** Consequently, `load_snapshot_checked()` / `hydrate_snapshot_bytes()` **never trusts checksum validity alone**. Every snapshot is treated as untrusted input even when its 256-bit `blake3` digest matches.

---

## 3. Structural Defense-in-Depth Guarantees

Before exposing a hydrated `FileIndex` to callers, `crates/kanso-indexer/src/persistence.rs` enforces:

1. **Pre-Allocation Caps:** Rejects hostile header counts (`entry_count > 50_000_000`, `lower_slab_len` / `orig_slab_len > 2 GiB`, `orig_refs_count > entry_count`, `ext_count > u16::MAX`, `volume_count > 64`, `total_mft_mappings > 50_000_000`) *before* allocating any `Vec`.
2. **Exact Byte Accounting:** Rejects truncated sections, arithmetic overflows, non-zero reserved bytes, and **any unexpected trailing bytes** after the last section.
3. **Enum, Flag & UTF-8 Validation:** Rejects invalid `VolumeSyncState` discriminants, non-ASCII-alphabetic drive letters, unknown flag bits outside `ALL_KNOWN_FLAGS`, invalid UTF-8 in extension/name slabs, and out-of-range `ext_id`s.
4. **Cross-Field & Acyclic Graph Validation:** Verifies every `NameSpan` and `OrigNameRef` lies within its slab, `orig_refs` is strictly sorted, every `mft_to_slot` target and `volume.root_slot` is in-bounds, and runs an $O(n)$ cycle check over the entire `parents` graph.
5. **Safe Failure & Automatic Rebuild:** Any validation failure returns `PersistenceError` (`io::ErrorKind::InvalidData`), never panics, never exposes a half-hydrated `FileIndex`, and allows the caller to cleanly rebuild the index from scratch.
6. **Crash-Safe Atomic Replacement:** `save_snapshot_checked()` writes to a unique sibling `.kanso_snap_*.tmp` file via `tempfile::NamedTempFile`, calls `sync_all()`, and atomically replaces the target via `persist()`, preserving the last known-good snapshot on failure.
